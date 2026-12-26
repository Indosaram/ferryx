//! Daemon-side supervisor lease client (plan todo 3, part B: relay I/O and wiring).
//!
//! Drives the pure [`RoleMachine`] of [`crate::daemon::supervisor_lease_role`]: it turns relay
//! session changes, ticks at the machine's own next deadline and acquire/release commands into
//! machine events, then executes the returned [`Action`]s in order: start/stop the hub through
//! a [`HubSwitch`], send acquire/renew/release over the relay control channel (a
//! [`LeaseTransport`]; the send time of each request is passed back with its ack), and persist
//! the snapshot to `supervisor-lease.json` (0600, atomic write, on the blocking pool). It never
//! touches PTYs and never restarts the daemon.
//!
//! [`SupervisorLeaseState`] is the cheap, cloneable view side-effect gates call before acting;
//! its [`SupervisorLeaseState::is_holder_now`] re-checks the deadline on both clocks at the
//! moment of use through the machine, never a cached flag.
//!
//! Rolling handover (plan todo 9): at the commit decision the predecessor freezes its client
//! (no request is sent afterwards) and hands `{machine_id, fence, deadline}` to the successor
//! through the handover transaction record. The successor seeds its machine with that fence,
//! so its first request is a renew with the same machine id and fence, never an acquire, and
//! its hub generation starts only once that renew is granted.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, oneshot, watch};

use crate::daemon::handover_transaction::SupervisorLeaseTransfer;
use crate::daemon::supervisor_lease_role::{
    Action, Event, LastRole, LeaseAck, Now, PersistedLease, Reservation, Role, RoleConfig,
    RoleMachine, StandDownReason,
};
use crate::remote::protocol::{
    SupervisorLeaseAck, SupervisorLeaseAcquire, SupervisorLeaseOutcome, SupervisorLeaseQuery,
    SupervisorLeaseRelease, SupervisorLeaseRenew, SupervisorLeaseRequest,
};
use crate::remote::relay_client::{LeaseCallError, RelayClient};
use ferryx_hub::supervisor_home::SupervisorId;

/// File under the remote data dir holding [`PersistedLease`].
pub const LEASE_FILE: &str = "supervisor-lease.json";
/// Marker left by `ferryx hub lease reset-capability`; a running client consumes it.
pub const RESET_CAPABILITY_MARKER: &str = "supervisor-lease.reset-capability";
/// Bound on one lease request's round trip over the control channel.
pub const LEASE_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Times a hand-back sends its release when the relay does not answer.
const HAND_BACK_RELEASE_ATTEMPTS: usize = 3;
/// How long an unconfirmed hand-back is retried at the lease cadence: the hand-back's grant
/// lapses at the relay after its TTL plus grace, after which nothing is left to give back.
const HAND_BACK_RETRY_FOR: Duration = Duration::from_secs(
    crate::account::supervisor_lease::TTL_SECS + crate::account::supervisor_lease::GRACE_SECS,
);
/// Bound on each relay call of a hand-back retry, which runs on the driver loop before a tick:
/// a relay that does not answer must not hold back queued commands for long. A retry whose
/// answer is lost is harmless: both the acquire (the row's own holder) and the release (same
/// holder and fence) are answered the same way when sent again.
const HAND_BACK_RETRY_CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the first relay session may take before boot counts as relay-unreachable.
pub const BOOT_UNREACHABLE_AFTER: Duration = Duration::from_secs(10);
/// Longest sleep between ticks while the relay refuses the lease (Unleased): the
/// `ferryx hub lease reset-capability` marker is picked up this soon.
const TICK: Duration = Duration::from_secs(1);
/// Longest sleep between ticks while this machine holds a leased grant: its wall-clock
/// deadline and a wall-clock jump (a system sleep) have no monotonic timer to wake on.
const WALL_CHECK: Duration = Duration::from_secs(5);
/// Longest sleep between ticks otherwise; the reset-capability marker is checked this often.
const IDLE_CHECK: Duration = Duration::from_secs(20);
/// Requests one burst of actions may send before the client waits for the next event.
const MAX_SENDS_PER_EVENT: usize = 4;
/// Margin past the previous holder's lease deadline before a new holder opens Slack.
pub const TAKEOVER_MARGIN: Duration = Duration::from_secs(5);
/// How long this machine may see the account without a lease holder before it alerts the
/// owner (`hub status` problem and the hub's start self-check line). Counted from the first
/// relay answer that shows the lease free (released, or lapsed past its TTL plus grace), so a
/// crashed holder alerts at the latest TTL + grace + this after its last renew, and a released
/// lease once no standby took it within this. Promotion takes a standby one acquire cadence
/// plus a checkpoint pull, far less.
pub const NO_HOLDER_ALERT_AFTER: Duration =
    Duration::from_secs(crate::account::supervisor_lease::TTL_SECS);
/// How much longer each further machine in the no-holder reporter order waits before it
/// raises the alert ([`SupervisorLeaseState::reporter_rank`]): the first reporter alerts
/// alone, and the next one only when the first stayed silent this long (offline, or stopped
/// by its owner), so the owner hears it once and still hears it when that machine is gone.
pub const NO_HOLDER_REPORTER_FALLBACK: Duration = Duration::from_secs(10 * 60);
/// Status code: this daemon's relay control session is down, so it cannot see who holds the
/// lease (status problem "lease unavailable").
pub const LEASE_RELAY_SESSION_DOWN: &str = "RELAY_SESSION_DOWN";
/// After a failed pull of the checkpoint a free lease records, how long the same checkpoint is
/// not asked for again: each attempt may move whole archives from every source.
const RECORDED_SYNC_RETRY: Duration =
    Duration::from_secs(3 * crate::account::supervisor_lease::RENEW_SECS);

/// Fetches the checkpoint a free lease records from a machine that has it, so a standby
/// missing it can still promote: [`crate::supervisor_move::PeerCheckpointSync`] in production.
#[async_trait::async_trait]
pub trait RecordedCheckpointSync: Send + Sync + 'static {
    /// Stores `recorded` here as a pulled checkpoint, taken from `holder` (the lease row's
    /// last holder) or else one of `peers` (lease-capable account machines) that serves
    /// exactly it, never from `me`. `None` when no source has it.
    async fn sync(
        &self,
        recorded: &str,
        holder: Option<String>,
        peers: Vec<String>,
        me: &str,
    ) -> Option<crate::supervisor_checkpoint::StoredCheckpoint>;
}

/// The relay side as the client sees it: [`RelayClient`] in production, a fake in tests.
#[async_trait::async_trait]
pub trait LeaseTransport: Send + Sync + 'static {
    /// Lease capability of the live control session; `None` while disconnected.
    fn subscribe_capability(&self) -> watch::Receiver<Option<bool>>;
    /// Whether the live control session's relay leases each supervisor bot separately
    /// (`supervisorLeaseV2`). Set before the session's capability is published, so it is
    /// current whenever [`Self::subscribe_capability`] shows a session.
    fn bots_capable(&self) -> bool {
        false
    }
    async fn call(
        &self,
        request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, LeaseCallError>;
    /// One bot registry request (`supervisorLeaseV2`); a relay without it is
    /// [`LeaseCallError::Unsupported`] and nothing is sent.
    async fn bot_call(
        &self,
        _request: crate::remote::protocol::SupervisorBotRequest,
    ) -> Result<crate::remote::protocol::SupervisorBotAck, LeaseCallError> {
        Err(LeaseCallError::Unsupported)
    }
}

#[async_trait::async_trait]
impl LeaseTransport for RelayClient {
    async fn bot_call(
        &self,
        request: crate::remote::protocol::SupervisorBotRequest,
    ) -> Result<crate::remote::protocol::SupervisorBotAck, LeaseCallError> {
        self.supervisor_bot_request(request, LEASE_CALL_TIMEOUT)
            .await
    }

    fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
        self.subscribe_lease_capability()
    }

    fn bots_capable(&self) -> bool {
        self.lease_bots_capability()
    }

    async fn call(
        &self,
        request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, LeaseCallError> {
        self.supervisor_lease_request(request, LEASE_CALL_TIMEOUT)
            .await
    }
}

/// Why the holder of a bot could not be looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderLookupError {
    pub code: String,
    pub message: String,
}

/// Wire code of a holder lookup the relay could not be asked (no control session, no answer
/// in time); the caller may retry.
pub const SUPERVISOR_HOLDER_UNREACHABLE: &str = "SUPERVISOR_HOLDER_UNREACHABLE";

/// Finds the machine that holds a bot's lease (`SupervisorHolderLookup`, D2/D18) for a
/// machine that does not host that bot. A holder is cached until its lease would run out; a
/// caller that was refused `SUPERVISOR_NOT_HOSTED` or `SUPERVISOR_HOLDER_*` by the cached
/// holder calls [`Self::note_refusal`] so the next lookup asks the relay again. The lookup is
/// read-only on the relay: it never touches the lease.
pub struct HolderLookup {
    cache: parking_lot::Mutex<std::collections::HashMap<String, CachedHolder>>,
    next_id: std::sync::atomic::AtomicU64,
}

struct CachedHolder {
    holder: crate::remote::protocol::SupervisorBotHolder,
    until: tokio::time::Instant,
}

impl Default for HolderLookup {
    fn default() -> Self {
        Self::new()
    }
}

impl HolderLookup {
    pub fn new() -> Self {
        Self {
            cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
            next_id: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Test-only helper: seeds a live cached holder entry for `supervisor`.
    #[cfg(test)]
    pub(crate) fn cache_holder_for_test(
        &self,
        supervisor: &SupervisorId,
        holder: Option<crate::remote::protocol::SupervisorBotHolder>,
    ) {
        let mut cache = self.cache.lock();
        match holder {
            Some(holder) => {
                cache.insert(
                    supervisor.as_str().to_owned(),
                    CachedHolder {
                        holder,
                        until: tokio::time::Instant::now() + Duration::from_secs(60),
                    },
                );
            }
            None => {
                cache.remove(supervisor.as_str());
            }
        }
    }

    /// The currently cached live holder of `supervisor`, without contacting the relay.
    /// Used by `SUPERVISOR_NOT_HOSTED` refusals to preserve known holder details synchronously.
    pub fn cached(
        &self,
        supervisor: &SupervisorId,
    ) -> Option<crate::remote::protocol::SupervisorBotHolder> {
        let now = tokio::time::Instant::now();
        self.cache
            .lock()
            .get(supervisor.as_str())
            .filter(|entry| now < entry.until)
            .map(|entry| entry.holder.clone())
    }

    /// The machine holding bot `supervisor`'s lease now, `None` when no machine holds it. A
    /// relay without `supervisorLeaseV2` is `SUPERVISOR_RELAY_TOO_OLD` for a bot other than
    /// `default`; for `default` it is `None` (the caller keeps its v1 path). A refusal
    /// (an unknown or deleted bot) carries the relay's reason code.
    pub async fn holder(
        &self,
        transport: &dyn LeaseTransport,
        supervisor: &SupervisorId,
    ) -> Result<Option<crate::remote::protocol::SupervisorBotHolder>, HolderLookupError> {
        use crate::remote::protocol::{
            SupervisorBotOutcome, SupervisorBotRequest, SupervisorHolderLookup,
        };
        let now = tokio::time::Instant::now();
        if let Some(cached) = self.cache.lock().get(supervisor.as_str()) {
            if now < cached.until {
                return Ok(Some(cached.holder.clone()));
            }
        }
        let request_id = format!(
            "holder-{}",
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let request = SupervisorBotRequest::SupervisorHolderLookup(SupervisorHolderLookup {
            request_id: request_id.clone(),
            supervisor_id: supervisor.as_str().to_owned(),
        });
        let ack = match transport.bot_call(request).await {
            Ok(ack) => ack,
            Err(LeaseCallError::Unsupported) if supervisor.is_default() => return Ok(None),
            Err(LeaseCallError::Unsupported) => {
                return Err(HolderLookupError {
                    code: crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD.to_owned(),
                    message: crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD_HINT
                        .to_owned(),
                })
            }
            Err(error) => {
                return Err(HolderLookupError {
                    code: SUPERVISOR_HOLDER_UNREACHABLE.to_owned(),
                    message: error.to_string(),
                })
            }
        };
        if ack.request_id != request_id {
            return Err(HolderLookupError {
                code: SUPERVISOR_HOLDER_UNREACHABLE.to_owned(),
                message: "the relay answered another request".to_owned(),
            });
        }
        match ack.outcome {
            SupervisorBotOutcome::Ok => {}
            SupervisorBotOutcome::Refused | SupervisorBotOutcome::Unavailable => {
                self.cache.lock().remove(supervisor.as_str());
                return Err(HolderLookupError {
                    code: ack
                        .reason_code
                        .unwrap_or_else(|| SUPERVISOR_HOLDER_UNREACHABLE.to_owned()),
                    message: format!("the relay did not name a holder of {supervisor}"),
                });
            }
        }
        let bot = match ack.bot {
            Some(bot) if bot.supervisor_id == supervisor.as_str() => bot,
            Some(_) => {
                self.cache.lock().remove(supervisor.as_str());
                return Err(HolderLookupError {
                    code: SUPERVISOR_HOLDER_UNREACHABLE.to_owned(),
                    message: "the relay answered for another supervisor bot".to_owned(),
                });
            }
            None => {
                self.cache.lock().remove(supervisor.as_str());
                return Err(HolderLookupError {
                    code: SUPERVISOR_HOLDER_UNREACHABLE.to_owned(),
                    message: "the relay omitted the supervisor bot entry".to_owned(),
                });
            }
        };
        let holder = bot.holder;
        let mut cache = self.cache.lock();
        match &holder {
            Some(holder) if holder.expires_in_secs > 0 => {
                if let Some(until) = now.checked_add(Duration::from_secs(holder.expires_in_secs)) {
                    cache.insert(
                        supervisor.as_str().to_owned(),
                        CachedHolder {
                            holder: holder.clone(),
                            until,
                        },
                    );
                } else {
                    cache.remove(supervisor.as_str());
                }
            }
            _ => {
                cache.remove(supervisor.as_str());
            }
        }
        Ok(holder)
    }

    /// A call to the cached holder of `supervisor` was refused with `code`: a holder that
    /// no longer hosts the bot or no longer holds its lease is forgotten, so the next lookup
    /// re-resolves it. Returns whether it was forgotten.
    pub fn note_refusal(&self, supervisor: &SupervisorId, code: &str) -> bool {
        let stale = code == "SUPERVISOR_NOT_HOSTED" || code.starts_with("SUPERVISOR_HOLDER_");
        if stale {
            self.cache.lock().remove(supervisor.as_str());
        }
        stale
    }
}

/// Starts and stops the hub when the machine asks; `stop_hub` is the stand-down event.
pub trait HubSwitch: Send + Sync + 'static {
    fn start_hub(&self);
    fn stop_hub(&self, reason: StandDownReason);
}

/// Both clocks as one reading.
pub type LeaseClock = Arc<dyn Fn() -> Now + Send + Sync>;

/// Production clock. The monotonic side goes through Tokio's clock so paused-time tests
/// drive it; outside tests it is `std::time::Instant::now()`.
pub fn system_clock() -> LeaseClock {
    Arc::new(|| Now {
        mono: tokio::time::Instant::now().into_std(),
        wall: SystemTime::now(),
    })
}

/// Path of `supervisor-lease.json`, `None` when the remote data dir cannot be resolved.
pub fn lease_file_path() -> Option<PathBuf> {
    lease_file_path_for(&SupervisorId::default())
}

/// The lease file of bot `supervisor`: `supervisor-lease.json` for `default` (unchanged), else
/// `supervisor-lease-<id>.json`, so a machine that switches the bot it hosts never reads another
/// bot's latch, fence or holder.
pub fn lease_file_path_for(supervisor: &SupervisorId) -> Option<PathBuf> {
    crate::remote::auth::canonical_remote_dir().map(|dir| dir.join(lease_file_name(supervisor)))
}

/// [`LEASE_FILE`] for `default`, else `supervisor-lease-<id>.json`.
pub fn lease_file_name(supervisor: &SupervisorId) -> String {
    if supervisor.is_default() {
        LEASE_FILE.to_owned()
    } else {
        format!("supervisor-lease-{supervisor}.json")
    }
}

/// What boot assumes when `supervisor-lease.json` exists but cannot be read or parsed: the
/// capability latch set and no held fence, so an enrolled machine starts as
/// Standby{unknown} and acquires through the relay, never Holder with fence 0.
fn unreadable_lease() -> PersistedLease {
    PersistedLease {
        last_role: LastRole::Standby,
        lease_capable: true,
        ..PersistedLease::default()
    }
}

/// Reads `supervisor-lease.json`; `None` only when it does not exist. A file that cannot be
/// read or parsed is logged and read as [`unreadable_lease`] (fail closed). Blocking.
pub fn read_persisted(path: &Path) -> Option<PersistedLease> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "supervisor lease state is unreadable; starting as standby");
            return Some(unreadable_lease());
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(lease) => Some(lease),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "supervisor lease state does not parse; starting as standby");
            Some(unreadable_lease())
        }
    }
}

/// Writes `supervisor-lease.json` (0600, atomic rename). Blocking.
pub fn write_persisted(path: &Path, lease: &PersistedLease) -> std::io::Result<()> {
    ferryx_foundation::remote_paths::write_private_json_unlocked(path, lease)
}

/// Reads `supervisor-lease.json` on the blocking pool ([`read_persisted`]); a read that could
/// not run counts as unreadable.
pub async fn load_persisted(path: Option<PathBuf>) -> Option<PersistedLease> {
    let path = path?;
    match ferryx_foundation::blocking::run_blocking(move || Ok(read_persisted(&path))).await {
        Ok(lease) => lease,
        Err(error) => {
            tracing::warn!(
                "supervisor lease state was not read: {}; starting as standby",
                error.message
            );
            Some(unreadable_lease())
        }
    }
}

/// `ferryx hub lease reset-capability`: clears the capability latch for a deliberate relay
/// downgrade, the same way the machine does on `CapabilityReset`, and leaves a marker so a
/// running daemon forgets its in-memory latch too. Blocking.
pub fn reset_capability_latch(path: &Path) -> std::io::Result<()> {
    let lease = PersistedLease {
        last_role: LastRole::Holder,
        last_fence: 0,
        holder_machine_id: None,
        lease_capable: false,
        ..read_persisted(path).unwrap_or_default()
    };
    write_persisted(path, &lease)?;
    let marker = path.with_file_name(RESET_CAPABILITY_MARKER);
    ferryx_foundation::remote_paths::write_private_json_unlocked(
        &marker,
        &serde_json::json!({"reset": true}),
    )
}

struct StateInner {
    account: Option<String>,
    machine_id: String,
    /// The one bot this client leases (the machine's hosted bot).
    supervisor: SupervisorId,
    /// Validity of one grant counted from its request's send time (TTL - margin).
    valid_for: Duration,
    machine: parking_lot::Mutex<RoleMachine>,
    role_tx: watch::Sender<Role>,
    clock: LeaseClock,
    /// Fence and wall-clock stand-down deadline of the newest grant that made this machine
    /// Holder; what a handover hands to the successor.
    grant: parking_lot::Mutex<Option<(u64, SystemTime)>>,
    /// Set from the handover commit decision on: the client sends no lease request.
    handed_over: AtomicBool,
    /// From the last granted acquire that displaced another holder: when it was answered
    /// (local monotonic clock) and how long the previous holder's deadline could still run.
    takeover: parking_lot::Mutex<Option<(tokio::time::Instant, Duration)>>,
    /// The running client's command queue (weak, so the state never keeps the client alive);
    /// `None` for a state without a client.
    commands: Option<mpsc::WeakSender<LeaseCommand>>,
    /// Since when (monotonic, lease clock) this daemon has seen the account without a lease
    /// holder: the relay session is up and its newest answer shows the lease free. `None`
    /// otherwise (a holder is known, no answer yet, the session is down, or this daemon runs the
    /// hub).
    no_holder_since: parking_lot::Mutex<Option<std::time::Instant>>,
    /// True while this daemon's relay control session is down (closed after it was up, or never
    /// up past the boot wait): it cannot see the lease, so no no-holder span runs and
    /// [`SupervisorLeaseState::unavailable`] reports it.
    relay_down: AtomicBool,
    /// The lease row's last holder, from the newest answer that showed the lease free: ranked
    /// last among the no-holder reporters ([`SupervisorLeaseState::reporter_rank`]).
    free_row_holder: parking_lot::Mutex<Option<String>>,
    /// The promotion inputs, read for the owner's stop: a machine whose hub the owner stopped
    /// never raises the no-holder alert.
    checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
    /// What the newest relay answer said: `Some(true)` the lease is free, `Some(false)` a
    /// machine holds it (or a move reserved it); `None` before an answer or while this daemon
    /// runs the hub.
    relay_free: parking_lot::Mutex<Option<bool>>,
    /// True once this session's relay reported a free lease's span
    /// ([`SupervisorLeaseAck::no_holder`]): it records who told the owner, so the reporter
    /// order defers to that record. False for a relay that predates it.
    relay_spans: AtomicBool,
    /// The machine the relay records as having told the owner about the current free span.
    span_reporter: parking_lot::Mutex<Option<String>>,
    /// The relay's key of the current free span: the free row's fence and when it went free
    /// ([`crate::remote::protocol::SupervisorLeaseNoHolder::since`]); `None` without a free
    /// answer from a relay that names both.
    span_since: parking_lot::Mutex<Option<(u64, u64)>>,
    /// The span (its anchor) this machine's no-holder line was about once that line reached
    /// the owner ([`SupervisorLeaseState::note_no_holder_delivered`]). Sent with each query
    /// while it is the current span, so the relay records this machine as its reporter; a line
    /// about an earlier span never counts for a later one.
    no_holder_delivered: parking_lot::Mutex<Option<Option<(u64, u64)>>>,
    /// Whether this daemon's view of the lease is settled enough for the hub's self-check to
    /// record an outcome ([`SupervisorLeaseState::view_settled`]).
    view_settled: watch::Sender<bool>,
    /// Whether the relay answered a lease request yet ([`SupervisorLeaseState::first_answer`]).
    acked: AtomicBool,
    first_answer: watch::Sender<bool>,
    /// True once the account has been without a holder for longer than
    /// [`NO_HOLDER_ALERT_AFTER`]; watched so the owner alert is raised and cleared on the change.
    no_holder_alert: watch::Sender<bool>,
    /// From the newest relay ack that carried them: the account machines the relay saw speak
    /// the lease protocol, and the account's enrolled machine count.
    lease_peers: parking_lot::Mutex<Option<LeasePeers>>,
}

/// The relay's view of which account machines speak the lease protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeasePeers {
    /// Relay machine ids that asked for this bot's lease, this machine included.
    pub capable: Vec<String>,
    /// Relay machine ids that speak the protocol, whichever bot they run, this machine included.
    /// `None` from a relay that tells them apart only per bot.
    pub speaking: Option<Vec<String>>,
    pub account_machine_count: Option<u32>,
}

/// Cheap, cloneable view of the hub role shared with every side-effect gate.
#[derive(Clone)]
pub struct SupervisorLeaseState {
    inner: Arc<StateInner>,
}

impl SupervisorLeaseState {
    fn new(
        account: Option<String>,
        machine_id: String,
        supervisor: SupervisorId,
        valid_for: Duration,
        machine: RoleMachine,
        clock: LeaseClock,
        commands: Option<mpsc::WeakSender<LeaseCommand>>,
        checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
    ) -> Self {
        let (role_tx, _) = watch::channel(machine.role().clone());
        // A hub this daemon runs (or a relay that cannot arbitrate) needs no relay answer.
        let settled = machine.role().runs_hub() || matches!(machine.role(), Role::Unleased { .. });
        Self {
            inner: Arc::new(StateInner {
                account,
                machine_id,
                supervisor,
                valid_for,
                machine: parking_lot::Mutex::new(machine),
                role_tx,
                clock,
                grant: parking_lot::Mutex::new(None),
                handed_over: AtomicBool::new(false),
                takeover: parking_lot::Mutex::new(None),
                commands,
                no_holder_since: parking_lot::Mutex::new(None),
                relay_down: AtomicBool::new(false),
                free_row_holder: parking_lot::Mutex::new(None),
                checkpoints,
                relay_free: parking_lot::Mutex::new(None),
                relay_spans: AtomicBool::new(false),
                span_reporter: parking_lot::Mutex::new(None),
                span_since: parking_lot::Mutex::new(None),
                no_holder_delivered: parking_lot::Mutex::new(None),
                view_settled: watch::channel(settled).0,
                acked: AtomicBool::new(false),
                first_answer: watch::channel(false).0,
                no_holder_alert: watch::channel(false).0,
                lease_peers: parking_lot::Mutex::new(None),
            }),
        }
    }

    /// Account this machine is enrolled in; `None` for account-less/selfhost.
    pub fn account(&self) -> Option<String> {
        self.inner.account.clone()
    }

    /// The bot this lease is for.
    pub fn supervisor(&self) -> &SupervisorId {
        &self.inner.supervisor
    }

    pub fn role(&self) -> Role {
        self.inner.machine.lock().role().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Role> {
        self.inner.role_tx.subscribe()
    }

    /// Fence to stamp on side effects: the holder's fence, 0 otherwise (0 = unleased mode).
    pub fn current_fence(&self) -> u64 {
        self.inner.machine.lock().fence().unwrap_or(0)
    }

    /// Strict holder check against both clocks read now (deadline and clock-jump rules of the
    /// machine); call before every side effect.
    pub fn is_holder_now(&self) -> bool {
        let now = (self.inner.clock)();
        self.inner.machine.lock().is_holder_now(now)
    }

    /// [`Self::is_holder_now`] or Provisional (offline single-machine hub).
    pub fn may_act_now(&self) -> bool {
        let now = (self.inner.clock)();
        self.inner.machine.lock().may_act_now(now)
    }

    /// The fence a release can be sent for right now (leased holder on an open capable
    /// session); `None` when no release could reach the relay.
    fn releasable_fence(&self) -> Option<u64> {
        let now = (self.inner.clock)();
        self.inner.machine.lock().releasable_fence(now)
    }

    /// The fence a final release of this machine's own hold is due at ([`RoleMachine::held_fence`]);
    /// `None` once a handover gave the hold to the successor.
    pub fn held_fence(&self) -> Option<u64> {
        if self.handed_over() {
            return None;
        }
        self.inner.machine.lock().held_fence()
    }

    /// Status hint, e.g. the `RELAY_LEASE_UNSUPPORTED` reset-capability hint.
    pub fn status_hint(&self) -> Option<&'static str> {
        self.inner.machine.lock().status_hint()
    }

    pub fn snapshot(&self) -> PersistedLease {
        self.inner.machine.lock().snapshot().clone()
    }

    /// Seconds until the held grant's local stand-down deadline (TTL - margin from its send
    /// time, wall clock); 0 without a leased grant for the current fence.
    pub fn lease_expires_in(&self) -> u64 {
        let fence = self.current_fence();
        let grant = *self.inner.grant.lock();
        match grant {
            Some((granted, deadline)) if fence != 0 && granted == fence => deadline
                .duration_since((self.inner.clock)().wall)
                .map_or(0, |left| left.as_secs()),
            _ => 0,
        }
    }

    /// How long this daemon has seen the account without a lease holder; `None` while a holder
    /// is known or this daemon runs the hub.
    pub fn no_holder_for(&self) -> Option<Duration> {
        let since = (*self.inner.no_holder_since.lock())?;
        Some((self.inner.clock)().mono.saturating_duration_since(since))
    }

    /// Whether this machine reports the account without a holder to the owner, as of the last
    /// [`Self::refresh_no_holder`]: the span has run past its reporter deadline
    /// ([`Self::alert_after`]) and the owner has not stopped the hub here. `hub status` and the
    /// hub's self-check line both read this.
    pub fn no_holder_alert(&self) -> bool {
        *self.inner.no_holder_alert.borrow()
    }

    /// Changes of [`Self::no_holder_alert`].
    pub fn subscribe_no_holder_alert(&self) -> watch::Receiver<bool> {
        self.inner.no_holder_alert.subscribe()
    }

    /// Why this daemon cannot see the lease now: its relay control session is down. `None`
    /// while the session is up, before the first one (the boot wait reports that), or while
    /// this daemon runs the hub.
    pub fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        if let Role::Unleased { reason } = self.role() {
            if reason == crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD {
                return Some((
                    crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD,
                    crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD_HINT,
                ));
            }
            if reason == crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED {
                return Some((
                    crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED,
                    "a supervisor bot other than default needs an account enrollment",
                ));
            }
        }
        (self.inner.relay_down.load(Ordering::SeqCst) && !self.role().runs_hub()).then_some((
            LEASE_RELAY_SESSION_DOWN,
            "relay session down; no machine is known to hold the lease",
        ))
    }

    /// The hub's line telling the owner that no machine holds the lease, about the span
    /// anchored at `span` ([`Self::no_holder_span`] when it was queued), reached the owner
    /// (just now, or before a restart). While that is the current span every query tells the
    /// relay, which records this machine as the span's reporter (the first one wins) so no other
    /// machine raises it, and this one keeps its alert. Kept until a holder is known again;
    /// ignored while this daemon runs the hub.
    pub fn note_no_holder_delivered(&self, span: Option<(u64, u64)>) {
        if !self.role().runs_hub() {
            *self.inner.no_holder_delivered.lock() = Some(span);
        }
    }

    /// Whether this machine told the owner about the current no-holder span: a delivered line
    /// about another span (an earlier one, or one this view cannot place) does not count.
    pub fn no_holder_delivered(&self) -> bool {
        let span = *self.inner.span_since.lock();
        *self.inner.no_holder_delivered.lock() == Some(span)
    }

    /// The relay's anchor of the account's current span without a holder
    /// ([`crate::remote::protocol::SupervisorLeaseNoHolder::since`]); `None` while a holder is known, the relay session
    /// is down, or the relay predates the anchor.
    pub fn no_holder_span(&self) -> Option<(u64, u64)> {
        *self.inner.span_since.lock()
    }

    /// Whether the hub's self-check may record an outcome from this view of the lease: this
    /// daemon runs the hub, the relay cannot arbitrate or is unreachable, the relay shows a
    /// holder, or it shows the lease free and the no-holder alert is decided (raised, or never
    /// raised here). False before the first relay answer and while a free span is still short
    /// of this machine's alert deadline: an outcome recorded then ("ok") would reset the record
    /// of a line already told, after a restart or a relay session flap.
    pub fn view_settled(&self) -> bool {
        *self.inner.view_settled.borrow()
    }

    /// True once this client is done with its first answer from the relay, a pull and a second
    /// acquire it led to included, or once it knows the relay will not answer. Unlike
    /// [`Self::view_settled`] it does not wait for a free lease to find a holder, so a person
    /// who just hosted a bot hears at once why it has none.
    pub fn subscribe_first_answer(&self) -> watch::Receiver<bool> {
        self.inner.first_answer.subscribe()
    }

    fn note_burst_done(&self) {
        if self.inner.acked.load(Ordering::SeqCst)
            || self.inner.relay_down.load(Ordering::SeqCst)
            || matches!(self.role(), Role::Unleased { .. })
        {
            self.inner
                .first_answer
                .send_if_modified(|done| !std::mem::replace(done, true));
        }
    }

    /// Changes of [`Self::view_settled`].
    pub fn subscribe_view_settled(&self) -> watch::Receiver<bool> {
        self.inner.view_settled.subscribe()
    }

    /// Keeps the newest relay answer's view of the lease (free, or held/reserved); an answer
    /// that says neither (unavailable, a renew refusal), or one that arrives after the session
    /// closed, changes nothing. A free answer from a relay that records spans also carries the
    /// span's age, which anchors the span here (so a restart or a session flap resumes it
    /// instead of starting over), and its reporter.
    fn note_relay_view(&self, ack: &SupervisorLeaseAck) {
        if self.inner.relay_down.load(Ordering::SeqCst) {
            return;
        }
        let free = match ack.outcome {
            SupervisorLeaseOutcome::Released => {
                !matches!(Reservation::from_wire(ack), Reservation::Live { .. })
            }
            SupervisorLeaseOutcome::Granted | SupervisorLeaseOutcome::Renewed => false,
            SupervisorLeaseOutcome::Refused => match ack.reason_code.as_deref() {
                // The relay refuses a free lease's checkpoint, never a held one's.
                Some(crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH) => true,
                Some("LEASE_HELD" | "LEASE_RESERVED") => false,
                _ => return,
            },
            SupervisorLeaseOutcome::Unavailable => return,
        };
        *self.inner.relay_free.lock() = Some(free);
        *self.inner.free_row_holder.lock() = ack.holder_machine_id.clone().filter(|_| free);
        match (&ack.no_holder, free) {
            (Some(span), true) => {
                self.inner.relay_spans.store(true, Ordering::SeqCst);
                *self.inner.span_reporter.lock() = span.reported_by.clone();
                *self.inner.span_since.lock() = span.fence.zip(span.since);
                if let Some(age) = span.free_for_secs {
                    let now = (self.inner.clock)().mono;
                    let since = now.checked_sub(Duration::from_secs(age)).unwrap_or(now);
                    *self.inner.no_holder_since.lock() = Some(since);
                }
            }
            // A free answer without the span (an acquire refused for its checkpoint) keeps the
            // span this machine knows: only a holder ends it.
            (_, true) => {}
            (_, false) => {
                *self.inner.span_reporter.lock() = None;
                *self.inner.span_since.lock() = None;
            }
        }
        self.refresh_no_holder();
    }

    /// Re-reads the role and the relay's view at the current time: starts or ends the no-holder
    /// span and raises or clears [`Self::no_holder_alert`], notifying its watchers on a change.
    pub fn refresh_no_holder(&self) {
        let role = self.role();
        self.update_no_holder(&role);
    }

    fn update_no_holder(&self, role: &Role) {
        let free = {
            let mut relay_free = self.inner.relay_free.lock();
            if role.runs_hub() || self.inner.relay_down.load(Ordering::SeqCst) {
                *relay_free = None;
            }
            *relay_free
        };
        // Only a relay that is reachable and says the lease is free counts: a closed session or
        // a standby that has not heard an answer yet knows nothing about the account.
        let none = !role.runs_hub() && free == Some(true);
        // The clock is read only while a no-holder span is open or opening: every driver wake
        // calls this, and a holder's wake budget is what keeps its renew cadence, so a holder
        // must not pay for a span it does not have.
        let alert = if none {
            let now = (self.inner.clock)().mono;
            let since = *self.inner.no_holder_since.lock().get_or_insert(now);
            self.alert_after().is_some_and(|after| {
                after.is_zero() || now.saturating_duration_since(since) > after
            })
        } else {
            *self.inner.no_holder_since.lock() = None;
            if role.runs_hub() || free == Some(false) {
                // A machine holds the lease (or this one runs the hub): the span is over.
                *self.inner.no_holder_delivered.lock() = None;
                *self.inner.span_reporter.lock() = None;
                *self.inner.span_since.lock() = None;
            }
            false
        };
        let settled = role.runs_hub()
            || matches!(role, Role::Unleased { .. })
            || self.inner.relay_down.load(Ordering::SeqCst)
            || match free {
                None => false,
                Some(false) => true,
                Some(true) => alert || self.alert_after().is_none(),
            };
        self.inner.view_settled.send_if_modified(|current| {
            let changed = *current != settled;
            *current = settled;
            changed
        });
        self.inner.no_holder_alert.send_if_modified(|current| {
            let changed = *current != alert;
            if changed {
                if alert {
                    tracing::warn!(
                        rank = self.reporter_rank(),
                        "no machine has held the supervisor lease for over {}s",
                        NO_HOLDER_ALERT_AFTER.as_secs()
                    );
                } else {
                    tracing::info!("a supervisor lease holder is known again");
                }
                *current = alert;
            }
            changed
        });
    }

    /// How long the account must be without a holder before this machine raises the alert
    /// (zero: at once), `None` when it never does for this span:
    /// - the owner stopped the hub here: never;
    /// - the relay records the span's reporter: this machine (it told the owner before a
    ///   restart or a session flap) at once, any other never;
    /// - the relay records spans and nobody reported yet: [`NO_HOLDER_ALERT_AFTER`] plus
    ///   [`NO_HOLDER_REPORTER_FALLBACK`] for each machine ranked before it
    ///   ([`Self::reporter_rank`]), so a later one reports only when the earlier ones stayed
    ///   silent;
    /// - a relay that predates the record: only the first in the order, at
    ///   [`NO_HOLDER_ALERT_AFTER`]; a later one never (every machine before it still speaks to
    ///   the relay, which drops a machine from the list once it falls silent).
    fn alert_after(&self) -> Option<Duration> {
        if self.inner.checkpoints.hub_stopped() {
            return None;
        }
        if let Some(reporter) = self.inner.span_reporter.lock().as_deref() {
            return (reporter == self.inner.machine_id).then_some(Duration::ZERO);
        }
        let rank = self.reporter_rank();
        if !self.inner.relay_spans.load(Ordering::SeqCst) {
            return (rank == 0).then_some(NO_HOLDER_ALERT_AFTER);
        }
        let rank = u32::try_from(rank).unwrap_or(u32::MAX);
        Some(NO_HOLDER_ALERT_AFTER.saturating_add(NO_HOLDER_REPORTER_FALLBACK.saturating_mul(rank)))
    }

    /// This machine's place in the account's no-holder reporter order: the lease-capable
    /// machines the relay names (this one included) by machine id, with the free row's last
    /// holder (stopped by its owner or lost, the least likely to report) last. Every machine
    /// derives the same order from the same relay answer, so exactly one reports first and the
    /// next one only [`NO_HOLDER_REPORTER_FALLBACK`] later. 0 without the relay's list.
    fn reporter_rank(&self) -> usize {
        let Some(peers) = self.lease_peers() else {
            return 0;
        };
        let me = self.inner.machine_id.as_str();
        let last = self.inner.free_row_holder.lock().clone();
        let mut ranked: Vec<(bool, &str)> = peers
            .capable
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(me))
            .map(|id| (last.as_deref() == Some(id), id))
            .collect();
        ranked.sort_unstable();
        ranked.dedup();
        ranked.iter().position(|(_, id)| *id == me).unwrap_or(0)
    }

    /// When the no-holder alert is due (lease clock, monotonic), `None` when it is raised
    /// already, a holder is known or this machine never alerts (its hub is stopped).
    fn no_holder_alert_due(&self) -> Option<std::time::Instant> {
        if self.no_holder_alert() {
            return None;
        }
        let since = (*self.inner.no_holder_since.lock())?;
        Some(since + self.alert_after()? + Duration::from_secs(1))
    }

    /// The newest relay answer naming the account machines that speak the lease protocol;
    /// `None` before one arrived or from a relay that predates the field.
    pub fn lease_peers(&self) -> Option<LeasePeers> {
        self.inner.lease_peers.lock().clone()
    }

    /// Keeps what a relay answer tells about the account: the lease-capable machines and
    /// whether the lease is free ([`Self::note_relay_view`]).
    fn note_ack(&self, ack: &SupervisorLeaseAck) {
        self.note_lease_peers(ack);
        self.note_relay_view(ack);
        self.inner.acked.store(true, Ordering::SeqCst);
    }

    /// Keeps the lease-capable machines of `ack`; an ack without them changes nothing.
    fn note_lease_peers(&self, ack: &SupervisorLeaseAck) {
        if let Some(capable) = &ack.lease_capable_machines {
            *self.inner.lease_peers.lock() = Some(LeasePeers {
                capable: capable.clone(),
                speaking: ack.account_lease_machines.clone(),
                account_machine_count: ack.account_machine_count,
            });
        }
    }

    /// The grant this machine holds right now (fence and wall-clock stand-down deadline), for
    /// a client rebound to a replaced relay to resume; `None` unless a leased holder now.
    pub fn live_grant(&self) -> Option<LiveGrant> {
        let fence = self.current_fence();
        if fence == 0 || !self.is_holder_now() {
            return None;
        }
        match *self.inner.grant.lock() {
            Some((granted, deadline)) if granted == fence => Some(LiveGrant { fence, deadline }),
            _ => None,
        }
    }

    /// True while a handover commit froze this client (no lease request is sent).
    pub fn handed_over(&self) -> bool {
        self.inner.handed_over.load(Ordering::SeqCst)
    }

    /// Handover commit decision: stops every further lease request and returns the held lease
    /// for the successor; `None` when this machine is not a leased holder right now (fence 0,
    /// standby, past the deadline), in which case the successor boots the normal way.
    pub fn freeze_for_handover(&self) -> Option<SupervisorLeaseTransfer> {
        // Frozen first, so no request is started after the lease was read.
        self.inner.handed_over.store(true, Ordering::SeqCst);
        let fence = self.current_fence();
        if fence == 0 || !self.is_holder_now() {
            return None;
        }
        let (granted, deadline) = (*self.inner.grant.lock())?;
        if granted != fence {
            return None;
        }
        let deadline_unix_ms =
            u64::try_from(deadline.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?;
        Some(SupervisorLeaseTransfer {
            machine_id: self.inner.machine_id.clone(),
            fence,
            deadline_unix_ms,
            supervisor_id: self.inner.supervisor.to_string(),
        })
    }

    /// The commit decision was not written: this daemon keeps the hub and renews again.
    pub fn thaw_after_failed_handover(&self) {
        self.inner.handed_over.store(false, Ordering::SeqCst);
    }

    /// How long this holder must still wait before it opens Slack after a takeover: the
    /// previous holder's remaining lease (`previous_expires_in_secs`) plus 5s, counted on the
    /// local monotonic clock from the acquire ack. Zero without a takeover or once it passed.
    pub fn takeover_wait(&self) -> Duration {
        let Some((acked_at, previous)) = *self.inner.takeover.lock() else {
            return Duration::ZERO;
        };
        (acked_at + previous + TAKEOVER_MARGIN)
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// Starts the takeover wait from a granted acquire ack. A refusal (or any other outcome)
    /// grants nothing, so its `previous_expires_in_secs` never starts a wait.
    fn note_acquire_ack(&self, ack: &SupervisorLeaseAck) {
        if ack.outcome != SupervisorLeaseOutcome::Granted {
            return;
        }
        if let Some(previous) = ack.previous_expires_in_secs {
            *self.inner.takeover.lock() =
                Some((tokio::time::Instant::now(), Duration::from_secs(previous)));
        }
    }

    /// Feeds one event at the current time and publishes the role. The lock is never held
    /// across an await.
    fn handle(&self, event: Event) -> Vec<Action> {
        let now = (self.inner.clock)();
        let granted = match &event {
            Event::AcquireAck {
                sent_at,
                ack: LeaseAck::Granted { fence, .. },
            }
            | Event::RenewAck {
                sent_at,
                ack: LeaseAck::Granted { fence, .. },
            } => Some((*fence, sent_at.wall + self.inner.valid_for)),
            _ => None,
        };
        // The no-holder span only runs on a reachable relay's word: a session that closes (or
        // never opened past the boot wait) drops what the relay last said.
        match &event {
            Event::SessionOpened { .. } => {
                self.inner.relay_down.store(false, Ordering::SeqCst);
                // The relay behind the new session tells again whether it records spans.
                self.inner.relay_spans.store(false, Ordering::SeqCst);
            }
            Event::SessionClosed | Event::RelayUnreachableAtBoot => {
                self.inner.relay_down.store(true, Ordering::SeqCst);
                *self.inner.relay_free.lock() = None;
                *self.inner.span_since.lock() = None;
            }
            _ => {}
        }
        let (actions, role) = {
            let mut machine = self.inner.machine.lock();
            let actions = machine.handle(event, now);
            (actions, machine.role().clone())
        };
        self.update_no_holder(&role);
        if let Some((fence, deadline)) = granted {
            if role == (Role::Holder { fence }) {
                let mut grant = self.inner.grant.lock();
                let newer = match *grant {
                    Some((held, current)) if held == fence => deadline > current,
                    _ => true,
                };
                if newer {
                    *grant = Some((fence, deadline));
                }
            }
        }
        self.inner.role_tx.send_if_modified(|current| {
            let changed = *current != role;
            if changed {
                *current = role;
            }
            changed
        });
        actions
    }
}

/// The fence supervisor inputs are stamped with: asked of the lease right before each send.
impl crate::agent_control::fence::SupervisorFenceSource for SupervisorLeaseState {
    fn account(&self) -> Option<String> {
        SupervisorLeaseState::account(self)
    }

    fn supervisor_id(&self) -> String {
        self.inner.supervisor.to_string()
    }

    /// Both clocks read at the call, never a cached flag.
    fn is_holder_now(&self) -> bool {
        SupervisorLeaseState::is_holder_now(self)
    }

    /// A Provisional hub (offline single-machine boot) sends unfenced until its grant.
    fn may_act_now(&self) -> bool {
        SupervisorLeaseState::may_act_now(self)
    }

    /// 0 when this machine is not the holder.
    fn current_fence(&self) -> u64 {
        SupervisorLeaseState::current_fence(self)
    }

    /// A daemon refused this holder's fence: the hub stands down through the lease's own stop,
    /// and the client releases the lease (no more renewals, auto-acquire paused) so a later
    /// start cannot resurrect the generation on the stale fence.
    fn stand_down(&self) {
        crate::hub_runtime::stand_down_now();
        // The hub ran past its last checkpoint: the release must not record that as final.
        self.inner.checkpoints.forget_published();
        let commands = self
            .inner
            .commands
            .as_ref()
            .and_then(mpsc::WeakSender::upgrade);
        if let Some(commands) = commands {
            if let Err(error) = commands.try_send(LeaseCommand::FenceStale) {
                tracing::warn!("stale-fence release not queued: {error}");
            }
        }
    }
}

/// The handover commit freezes this lease and hands it to the successor.
impl crate::daemon::handover::SupervisorLeaseHandover for SupervisorLeaseState {
    fn freeze_for_handover(&self) -> Option<SupervisorLeaseTransfer> {
        SupervisorLeaseState::freeze_for_handover(self)
    }

    fn thaw_after_failed_handover(&self) {
        SupervisorLeaseState::thaw_after_failed_handover(self)
    }
}

/// Requests other daemon tasks make of the lease client.
enum LeaseCommand {
    Acquire {
        force: bool,
        reply: oneshot::Sender<Role>,
    },
    Release {
        reply: oneshot::Sender<Role>,
    },
    /// Release reserving the fence for `target` (a move); replies whether the relay released.
    /// The role changes only on a `Released` ack.
    ReleaseTo {
        target: String,
        reply: oneshot::Sender<bool>,
    },
    /// A failed move gives the lease reserved for this machine back to `to`; replies whether
    /// the relay released it reserved for `to`.
    HandBack {
        to: String,
        checkpoint: Option<String>,
        reply: oneshot::Sender<bool>,
    },
    /// The relay's view of the lease (a move's first step); `None` without an answer.
    Query {
        reply: oneshot::Sender<Option<SupervisorLeaseAck>>,
    },
    /// A daemon refused the held fence: release without a caller waiting.
    FenceStale,
}

/// Handle to a running lease client: the shared state plus acquire/release commands.
#[derive(Clone)]
pub struct SupervisorLeaseHandle {
    state: SupervisorLeaseState,
    commands: mpsc::Sender<LeaseCommand>,
}

impl SupervisorLeaseHandle {
    pub fn state(&self) -> &SupervisorLeaseState {
        &self.state
    }

    pub fn subscribe(&self) -> watch::Receiver<Role> {
        self.state.subscribe()
    }

    pub fn current_fence(&self) -> u64 {
        self.state.current_fence()
    }

    pub fn is_holder_now(&self) -> bool {
        self.state.is_holder_now()
    }

    /// Asks for the lease (`force` = takeover); returns the role once the request settled.
    /// `None` when the client task has ended.
    pub async fn acquire(&self, force: bool) -> Option<Role> {
        self.command(|reply| LeaseCommand::Acquire { force, reply })
            .await
    }

    /// Releases the lease and stands the hub down; auto-acquire pauses until [`Self::acquire`]
    /// or until the relay shows another machine holding the lease at a higher fence.
    pub async fn release(&self) -> Option<Role> {
        self.command(|reply| LeaseCommand::Release { reply }).await
    }

    /// [`Self::release`] reserving the released fence for `target` (the move target), with the
    /// last published checkpoint. True when the relay released the lease; only then does this
    /// machine stand down and pause auto-acquire. Without an open capable session, or when the
    /// relay does not answer `Released`, nothing is changed and the hub keeps running.
    pub async fn release_to(&self, target: &str) -> bool {
        let (reply, wait) = oneshot::channel();
        let command = LeaseCommand::ReleaseTo {
            target: target.to_owned(),
            reply,
        };
        if self.commands.send(command).await.is_err() {
            return false;
        }
        wait.await.unwrap_or(false)
    }

    /// A failed move's hand-back: the lease the previous holder released reserved for this
    /// machine goes back to `to`, reserved for it and recording `checkpoint` (its final one),
    /// so it can take it again at once. This machine never runs the hub for it. True when the
    /// relay released the lease reserved for `to`; a hand-back the relay did not answer is
    /// retried at the lease cadence until it does or the hand-back's grant lapsed.
    pub async fn hand_back(&self, to: &str, checkpoint: Option<&str>) -> bool {
        let (reply, wait) = oneshot::channel();
        let command = LeaseCommand::HandBack {
            to: to.to_owned(),
            checkpoint: checkpoint.map(str::to_owned),
            reply,
        };
        if self.commands.send(command).await.is_err() {
            return false;
        }
        wait.await.unwrap_or(false)
    }

    /// Asks the relay who holds the lease; `None` when it could not be asked.
    pub async fn query(&self) -> Option<SupervisorLeaseAck> {
        let (reply, wait) = oneshot::channel();
        self.commands
            .send(LeaseCommand::Query { reply })
            .await
            .ok()?;
        wait.await.ok().flatten()
    }

    async fn command(
        &self,
        build: impl FnOnce(oneshot::Sender<Role>) -> LeaseCommand,
    ) -> Option<Role> {
        let (reply, wait) = oneshot::channel();
        self.commands.send(build(reply)).await.ok()?;
        wait.await.ok()
    }
}

/// Inputs of [`spawn_supervisor_lease_client`] besides the transport and the hub switch.
pub struct LeaseClientConfig {
    pub role: RoleConfig,
    /// This machine's id (recorded as holder in the snapshot).
    pub machine_id: String,
    /// Account this machine is enrolled in; `None` for account-less/selfhost (Holder fence 0).
    pub account: Option<String>,
    /// The bot this client leases: the machine's hosted bot. Every frame names it to a
    /// `supervisorLeaseV2` relay; a bot other than `default` is never leased from an older one.
    pub supervisor: SupervisorId,
    /// `supervisor-lease.json`; `None` disables persistence.
    pub lease_file: Option<PathBuf>,
    pub clock: LeaseClock,
    /// The lease a handover predecessor handed this daemon at commit; `None` otherwise.
    pub handed_over: Option<SupervisorLeaseTransfer>,
    /// Checkpoints this machine holds and publishes (acquire/renew/release carry their ids).
    pub checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
    /// The live grant of the client this one replaces (a rebind to a replaced relay); the new
    /// client starts as Holder on it instead of standing the running hub down.
    pub resumed: Option<LiveGrant>,
    /// Pulls the checkpoint a free lease records when this standby lacks it; `None` leaves
    /// such a lease to machines that hold it already.
    pub recorded_sync: Option<Arc<dyn RecordedCheckpointSync>>,
}

/// A held grant: its fence and its wall-clock stand-down deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveGrant {
    pub fence: u64,
    pub deadline: SystemTime,
}

impl LeaseClientConfig {
    /// Production settings for `default`: standard timings, the canonical lease file, the
    /// system clocks.
    pub fn system(machine_id: impl Into<String>, account: Option<String>) -> Self {
        Self::system_for(machine_id, account, SupervisorId::default())
    }

    /// [`Self::system`] for the hosted bot `supervisor`, with that bot's lease file.
    pub fn system_for(
        machine_id: impl Into<String>,
        account: Option<String>,
        supervisor: SupervisorId,
    ) -> Self {
        Self {
            role: RoleConfig::default(),
            machine_id: machine_id.into(),
            account,
            lease_file: lease_file_path_for(&supervisor),
            supervisor,
            clock: system_clock(),
            handed_over: None,
            checkpoints: crate::supervisor_checkpoint::shared(),
            resumed: None,
            recorded_sync: Some(Arc::new(crate::supervisor_move::PeerCheckpointSync)),
        }
    }
}

/// Seeds the persisted lease with a lease handed over at handover commit: Holder with the
/// predecessor's fence, so the machine's first request is a renew of that fence. Ignored when
/// it names another machine or another bot, carries no fence, or its deadline already passed
/// (normal boot).
fn adopt_handed_lease(
    persisted: Option<PersistedLease>,
    handed: Option<&SupervisorLeaseTransfer>,
    machine_id: &str,
    supervisor: &SupervisorId,
    now: SystemTime,
) -> Option<PersistedLease> {
    let usable = handed.filter(|lease| {
        lease.machine_id == machine_id
            && lease.supervisor_id == supervisor.as_str()
            && lease.fence > 0
            && UNIX_EPOCH
                .checked_add(Duration::from_millis(lease.deadline_unix_ms))
                .is_some_and(|deadline| deadline > now)
    });
    let Some(lease) = usable else {
        return persisted;
    };
    Some(PersistedLease {
        last_role: LastRole::Holder,
        last_fence: lease.fence,
        holder_machine_id: Some(machine_id.to_owned()),
        lease_capable: true,
        ..persisted.unwrap_or_default()
    })
}

/// Loads the persisted lease, builds the role machine and spawns the client task, which runs
/// until every handle is dropped. The first relay session not showing up within
/// [`BOOT_UNREACHABLE_AFTER`] counts as relay-unreachable at boot (provisional rule).
pub async fn spawn_supervisor_lease_client<T, H>(
    config: LeaseClientConfig,
    transport: Arc<T>,
    hub: Arc<H>,
) -> (SupervisorLeaseHandle, tokio::task::JoinHandle<()>)
where
    T: LeaseTransport + ?Sized,
    H: HubSwitch + ?Sized,
{
    let persisted = load_persisted(config.lease_file.clone()).await;
    let persisted = adopt_handed_lease(
        persisted,
        config.handed_over.as_ref(),
        &config.machine_id,
        &config.supervisor,
        (config.clock)().wall,
    );
    let valid_for = config.role.ttl.saturating_sub(config.role.margin);
    let (mut machine, mut initial) = RoleMachine::new_for_bot(
        config.role,
        config.machine_id.clone(),
        config.account.is_some(),
        persisted,
        (config.clock)(),
        !config.supervisor.is_default(),
    );
    // A rebind keeps the grant the replaced client held, so the holder's generation runs on.
    let resumed = config.resumed.and_then(|grant| {
        let actions = machine.resume_grant(grant.fence, grant.deadline, (config.clock)())?;
        initial.extend(actions);
        Some((grant.fence, grant.deadline))
    });
    let (commands, command_rx) = mpsc::channel(8);
    let state = SupervisorLeaseState::new(
        config.account,
        config.machine_id,
        config.supervisor.clone(),
        valid_for,
        machine,
        config.clock.clone(),
        Some(commands.downgrade()),
        Arc::clone(&config.checkpoints),
    );
    *state.inner.grant.lock() = resumed;
    // Subscribed before the task starts, so no capability change can slip past it.
    let capability = transport.subscribe_capability();
    let driver = Driver {
        state: state.clone(),
        transport,
        supervisor: config.supervisor,
        hub,
        lease_file: config.lease_file,
        clock: config.clock,
        checkpoints: config.checkpoints,
        hand_back: parking_lot::Mutex::new(None),
        recorded_sync: config.recorded_sync,
        sync_retry: parking_lot::Mutex::new(None),
    };
    let task = ferryx_foundation::task::spawn(driver.run(initial, command_rx, capability));
    (SupervisorLeaseHandle { state, commands }, task)
}

struct Driver<T: ?Sized, H: ?Sized> {
    state: SupervisorLeaseState,
    transport: Arc<T>,
    /// The bot every frame leases ([`Driver::call`]).
    supervisor: SupervisorId,
    hub: Arc<H>,
    lease_file: Option<PathBuf>,
    clock: LeaseClock,
    checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
    /// A hand-back the relay has not confirmed yet, retried on each tick.
    hand_back: parking_lot::Mutex<Option<PendingHandBack>>,
    recorded_sync: Option<Arc<dyn RecordedCheckpointSync>>,
    /// The recorded checkpoint the last pull failed to find, and when it may be asked again.
    sync_retry: parking_lot::Mutex<Option<(String, tokio::time::Instant)>>,
}

/// A failed move's hand-back whose relay answer never arrived: retried at the lease cadence
/// until the relay answers it or `until` passes (the hand-back's own grant has lapsed then).
#[derive(Debug, Clone)]
struct PendingHandBack {
    to: String,
    checkpoint: Option<String>,
    /// The fence the hand-back's acquire was granted; `None` while that grant is unconfirmed.
    fence: Option<u64>,
    until: tokio::time::Instant,
}

/// One hand-back attempt's outcome.
enum HandBackStep {
    /// Released reserved for the previous holder.
    Released,
    /// The relay refused the acquire: this machine took nothing.
    NotGranted,
    /// Granted, then the relay refused the release: the row is no longer this grant.
    ReleaseRefused,
    /// No deciding answer; `fence` is the grant when it was confirmed.
    Unanswered { fence: Option<u64> },
}

impl HandBackStep {
    /// The relay confirmed it granted this machine the hand-back's lease.
    fn granted(&self) -> bool {
        matches!(
            self,
            Self::Released | Self::ReleaseRefused | Self::Unanswered { fence: Some(_) }
        )
    }
}

impl<T: LeaseTransport + ?Sized, H: HubSwitch + ?Sized> Driver<T, H> {
    async fn run(
        self,
        initial: Vec<Action>,
        mut commands: mpsc::Receiver<LeaseCommand>,
        mut capability: watch::Receiver<Option<bool>>,
    ) {
        self.execute(initial, false).await;
        let mut session_seen = false;
        let first = *capability.borrow_and_update();
        self.on_capability(first, &mut session_seen).await;
        let boot_deadline = tokio::time::sleep(BOOT_UNREACHABLE_AFTER);
        tokio::pin!(boot_deadline);
        let mut boot_pending = !session_seen;
        let mut capability_open = true;
        let tick = tokio::time::sleep(TICK);
        tokio::pin!(tick);
        loop {
            // The no-holder span grows with time alone: its alert is raised (or cleared) here.
            self.state.refresh_no_holder();
            // Every event can move the machine's next deadline, so the sleep is set again.
            tick.as_mut().reset(self.next_tick());
            tokio::select! {
                // Session changes first, so a command or tick never runs against a stale session.
                biased;
                changed = capability.changed(), if capability_open => {
                    let advertised = if changed.is_ok() {
                        *capability.borrow_and_update()
                    } else {
                        // The transport is gone: disconnected for good.
                        capability_open = false;
                        None
                    };
                    self.on_capability(advertised, &mut session_seen).await;
                    boot_pending &= !session_seen;
                }
                _ = &mut boot_deadline, if boot_pending => {
                    boot_pending = false;
                    self.feed(Event::RelayUnreachableAtBoot).await;
                }
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    let (event, reply) = match command {
                        LeaseCommand::Acquire { force, reply } => {
                            // An explicit acquire supersedes a hand-back still being retried.
                            *self.hand_back.lock() = None;
                            (Event::AcquireRequested { force }, Some(reply))
                        }
                        LeaseCommand::Release { reply } => (Event::ReleaseRequested, Some(reply)),
                        LeaseCommand::FenceStale => (Event::ReleaseRequested, None),
                        LeaseCommand::ReleaseTo { target, reply } => {
                            let _ = reply.send(self.release_to(target).await);
                            continue;
                        }
                        LeaseCommand::HandBack { to, checkpoint, reply } => {
                            let _ = reply.send(self.hand_back(to, checkpoint).await);
                            continue;
                        }
                        LeaseCommand::Query { reply } => {
                            let query = SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                                request_id: request_id(),
                                supervisor_id: None,
                                no_holder_reported: self.state.no_holder_delivered(),
                            });
                            let ack = self.call(query).await.ok();
                            if let Some(ack) = &ack {
                                self.state.note_ack(ack);
                            }
                            let _ = reply.send(ack);
                            continue;
                        }
                    };
                    self.feed_with(event, true).await;
                    if let Some(reply) = reply {
                        let _ = reply.send(self.state.role());
                    }
                }
                () = &mut tick => {
                    if self.consume_reset_marker().await {
                        self.feed(Event::CapabilityReset).await;
                    }
                    self.retry_hand_back().await;
                    self.feed(Event::Tick).await;
                }
            }
        }
    }

    /// When the next tick is due: the machine's own next deadline ([`RoleMachine::next_tick_at`])
    /// or the no-holder alert's, bounded by [`TICK`], [`WALL_CHECK`] or [`IDLE_CHECK`] for the
    /// current role.
    fn next_tick(&self) -> tokio::time::Instant {
        let (due, role) = {
            let machine = self.state.inner.machine.lock();
            (machine.next_tick_at(), machine.role().clone())
        };
        let due = match (due, self.state.no_holder_alert_due()) {
            (Some(due), Some(alert)) => Some(due.min(alert)),
            (due, alert) => due.or(alert),
        };
        let cap = match role {
            Role::Unleased { .. } => TICK,
            Role::Holder { fence } if fence > 0 => WALL_CHECK,
            _ => IDLE_CHECK,
        };
        let latest = tokio::time::Instant::now() + cap;
        due.map_or(latest, |due| {
            tokio::time::Instant::from_std(due).min(latest)
        })
    }

    /// `Some(capable)` = a control session is up, `None` = it closed. A bot other than
    /// `default` counts the session as capable only when its relay also leases bots
    /// (`supervisorLeaseV2`); otherwise the machine is `SUPERVISOR_RELAY_TOO_OLD`.
    async fn on_capability(&self, advertised: Option<bool>, session_seen: &mut bool) {
        match advertised {
            Some(lease_capable) => {
                *session_seen = true;
                let lease_capable = lease_capable
                    && (self.supervisor.is_default() || self.transport.bots_capable());
                self.feed(Event::SessionOpened { lease_capable }).await;
            }
            None if *session_seen => self.feed(Event::SessionClosed).await,
            None => {}
        }
    }

    /// Sends one lease frame for this client's bot: to a `supervisorLeaseV2` relay it names the
    /// bot (`default` included); to an older relay it goes without `supervisorId` (which that
    /// relay leases as `default`), and a frame for any other bot is never sent there.
    async fn call(
        &self,
        mut request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, LeaseCallError> {
        let bots = self.transport.bots_capable();
        if !bots && !self.supervisor.is_default() {
            return Err(LeaseCallError::Unsupported);
        }
        set_supervisor_id(&mut request, bots.then(|| self.supervisor.to_string()));
        self.transport.call(request).await
    }

    async fn feed(&self, event: Event) {
        self.feed_with(event, false).await;
    }

    /// `explicit`: a person's or the hub's command, not the machine's own cadence.
    async fn feed_with(&self, event: Event, explicit: bool) {
        let actions = self.state.handle(event);
        self.execute(actions, explicit).await;
    }

    /// Executes actions in order; acks of sent requests go back into the machine with the
    /// request's send time and their actions run in the same burst (bounded). A standby whose
    /// owner stopped the hub, or is moving the bot here, never takes part in auto-promotion: only
    /// `explicit` acquires go out.
    /// A standby that knows another holder asks the relay first and auto-acquires only when
    /// its checkpoint state allows it ([`Self::auto_acquire_allowed`]).
    /// A standby paused after a release asks the relay who holds the lease
    /// ([`Action::SendQuery`]); the answer goes back as [`Event::QueryAck`].
    async fn execute(&self, actions: Vec<Action>, explicit: bool) {
        let mut queue: VecDeque<Action> = actions.into();
        let mut sends = 0;
        while let Some(action) = queue.pop_front() {
            // Auto-promotion: a standby asks at its cadence with its newest checkpoint and the
            // relay (single writer) grants a free lease only against the recorded checkpoint;
            // a machine whose owner stopped the hub never auto-acquires, but still queries the
            // relay so it learns who currently holds the lease (for observation and lifecycle
            // forwarding).
            if matches!(action, Action::SendAcquire { .. })
                && !explicit
                && matches!(self.state.role(), Role::Standby { .. })
                && self.checkpoints.waits_for_a_person()
            {
                queue.push_front(Action::SendQuery);
                continue;
            }
            // While a hand-back is unconfirmed the relay may have granted this machine the lease
            // without telling it: the hand-back's retry is the only acquire it sends, so the
            // relay's own-row rule never hands that lease to this machine's cadence.
            if matches!(action, Action::SendAcquire { .. })
                && !explicit
                && self.hand_back.lock().is_some()
            {
                queue.push_front(Action::SendQuery);
                continue;
            }
            if matches!(action, Action::SendAcquire { force: false })
                && !explicit
                && matches!(
                    self.state.role(),
                    Role::Standby {
                        holder_machine_id: Some(_),
                        ..
                    }
                )
            {
                let (allowed, follow) = self.auto_acquire_allowed().await;
                queue.extend(follow);
                if !allowed {
                    continue;
                }
            } else if matches!(action, Action::SendAcquire { force: false })
                && !explicit
                && matches!(self.state.role(), Role::Standby { .. })
                && self.checkpoints.local().is_some_and(|local| local.pulled)
            {
                // The first acquire of a standby that knows no holder may be granted at once
                // against a checkpoint pulled earlier, which the hub then imports. Only the
                // lease's row says whether that is a released holder's final state or a lapsed
                // one's last report, so it is read first; the acquire goes out either way.
                let (_, follow) = self.auto_acquire_allowed().await;
                queue.extend(follow);
            }
            // `renew` selects the ack event: RenewAck for a renew, AcquireAck for an acquire;
            // `reported` is the checkpoint id a renew carries.
            let (request, renew, reported) = match action {
                Action::StartHub => {
                    self.hub.start_hub();
                    continue;
                }
                Action::StopHub { reason } => {
                    self.hub.stop_hub(reason);
                    continue;
                }
                Action::Persist(snapshot) => {
                    self.persist(snapshot).await;
                    continue;
                }
                Action::SendQuery => {
                    if self.state.handed_over() {
                        continue;
                    }
                    let query =
                        SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
                            request_id: request_id(),
                            supervisor_id: None,
                            no_holder_reported: self.state.no_holder_delivered(),
                        });
                    match self.call(query).await {
                        Ok(ack) => {
                            self.state.note_ack(&ack);
                            self.checkpoints
                                .note_query(&ack, &self.state.inner.machine_id);
                            let ack = LeaseAck::from_wire(&ack);
                            queue.extend(self.state.handle(Event::QueryAck { ack }));
                        }
                        Err(error) => tracing::debug!("supervisor lease query failed: {error}"),
                    }
                    continue;
                }
                Action::SendAcquire { force } => (
                    SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
                        request_id: request_id(),
                        supervisor_id: None,
                        // The relay grants a takeover only against the checkpoint it recorded.
                        checkpoint_id: self.checkpoints.local().map(|local| local.id),
                        force,
                    }),
                    false,
                    None,
                ),
                Action::SendRenew { fence } => {
                    let reported = self.checkpoints.unreported();
                    let renew =
                        SupervisorLeaseRequest::SupervisorLeaseRenew(SupervisorLeaseRenew {
                            request_id: request_id(),
                            supervisor_id: None,
                            fence,
                            checkpoint_id: reported.clone(),
                        });
                    (renew, true, reported)
                }
                Action::SendRelease { fence } => {
                    if self.state.handed_over() {
                        tracing::debug!("supervisor lease handed over; release not sent");
                        continue;
                    }
                    let release =
                        SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                            request_id: request_id(),
                            supervisor_id: None,
                            fence,
                            checkpoint_id: self.checkpoints.published(),
                            reserved_for: None,
                        });
                    let kept = self.kept_release().await;
                    // A release ack has no role effect. A failure leaves the relay lease to
                    // expire, and a kept final release to be sent again.
                    match self.call(release).await {
                        Ok(ack) => {
                            if let Some(kept) = kept {
                                kept.answered(&ack).await;
                            }
                            if ack.outcome != SupervisorLeaseOutcome::Released {
                                tracing::warn!(
                                    outcome = ?ack.outcome,
                                    reason = ?ack.reason_code,
                                    "supervisor lease release not acknowledged"
                                );
                            }
                        }
                        Err(error) => {
                            tracing::warn!("supervisor lease release not acknowledged: {error}")
                        }
                    }
                    continue;
                }
            };
            // After the handover commit decision the successor renews this lease; the
            // predecessor sends nothing more.
            if self.state.handed_over() {
                tracing::debug!("supervisor lease handed over; request not sent");
                continue;
            }
            if sends >= MAX_SENDS_PER_EVENT {
                tracing::warn!("supervisor lease request deferred to the next tick");
                continue;
            }
            sends += 1;
            let sent_at = (self.clock)();
            let role = self.state.role();
            let was_holder = matches!(role, Role::Holder { fence } if fence > 0);
            let ran = role.runs_hub();
            let kept = self.kept_release().await;
            let mut pulled = false;
            // Written before the request: its answer may be lost with this process.
            if !renew && !was_holder && self.checkpoints.note_asking() {
                if let Err(error) = self.checkpoints.save_takeover().await {
                    tracing::warn!(%error, "what a supervisor lease grant would owe was not recorded; the lease is not asked for yet");
                    continue;
                }
            }
            match self.call(request).await {
                Ok(ack) => {
                    self.state.note_ack(&ack);
                    if !renew {
                        self.state.note_acquire_ack(&ack);
                    }
                    if renew {
                        if let Some(id) =
                            reported.filter(|id| ack.checkpoint_id.as_deref() == Some(id.as_str()))
                        {
                            self.checkpoints.mark_reported(&id);
                        }
                        // The bot runs on here: a release kept by an earlier stop would end this
                        // hold. One kept for the release about to be sent stays.
                        if let Some(kept) = kept.filter(|_| {
                            matches!(
                                ack.outcome,
                                SupervisorLeaseOutcome::Granted | SupervisorLeaseOutcome::Renewed
                            ) && !self.checkpoints.releasing()
                        }) {
                            kept.granted().await;
                        }
                    } else if let Some(refusal) = crate::supervisor_checkpoint::refusal_of(&ack) {
                        self.checkpoints.note_refusal(Some(refusal));
                        pulled = self.sync_recorded(&ack).await;
                    } else if matches!(
                        ack.outcome,
                        SupervisorLeaseOutcome::Granted | SupervisorLeaseOutcome::Renewed
                    ) {
                        self.checkpoints.note_granted(
                            ack.checkpoint_id.as_deref(),
                            was_holder,
                            ack.fence,
                        );
                        if let Err(error) = self.checkpoints.save_takeover().await {
                            // Acting on the grant would let a restart publish an older copy.
                            tracing::error!(%error, "what this supervisor lease grant owes was not recorded; it is asked for again");
                            continue;
                        }
                        if let Some(kept) = kept {
                            kept.granted().await;
                        }
                    }
                    let ack = LeaseAck::from_wire(&ack);
                    let event = if renew {
                        Event::RenewAck { sent_at, ack }
                    } else {
                        Event::AcquireAck { sent_at, ack }
                    };
                    queue.extend(self.state.handle(event));
                    if !renew && ran && self.checkpoints.pending_import().is_some() {
                        // The hub ran without a lease until now (offline, or no relay): the role
                        // machine starts nothing, but the hub must take the granted state over.
                        self.hub.start_hub();
                    }
                    if pulled && !explicit && matches!(self.state.role(), Role::Standby { .. }) {
                        // Asked again now, not at the next cadence: a person who just hosted
                        // the bot is waiting for its hub.
                        queue.push_back(Action::SendAcquire { force: false });
                    }
                }
                // No ack: the machine retries at its cadence and the deadline rules apply.
                Err(error) => tracing::debug!("supervisor lease request failed: {error}"),
            }
        }
        self.state.note_burst_done();
    }

    /// The final release of this bot that waits for an answer, held against its other sender.
    async fn kept_release(&self) -> Option<crate::supervisor_final_release::KeptBeside> {
        crate::supervisor_final_release::KeptBeside::hold(
            self.lease_file.as_deref(),
            &self.supervisor,
        )
        .await
    }

    /// A move's release: sent only while this machine holds a releasable lease on an open
    /// capable session, reserving the fence for `target` with the last published checkpoint.
    /// Only a `Released` ack stands the hub down and pauses auto-acquire
    /// ([`Event::ReleaseAcknowledged`]); any other answer, or none, leaves the role, the
    /// running hub and auto-acquire as they were. Returns whether the relay released.
    async fn release_to(&self, target: String) -> bool {
        if self.state.handed_over() {
            tracing::debug!("supervisor lease handed over; move release not sent");
            return false;
        }
        let Some(fence) = self.state.releasable_fence() else {
            tracing::warn!(
                "supervisor lease move release not sent: no held lease on an open relay session"
            );
            return false;
        };
        let release = SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
            request_id: request_id(),
            supervisor_id: None,
            fence,
            checkpoint_id: self.checkpoints.published(),
            reserved_for: Some(target),
        });
        match self.call(release).await {
            Ok(ack) if ack.outcome == SupervisorLeaseOutcome::Released => {
                self.feed_with(Event::ReleaseAcknowledged { moved: true }, true)
                    .await;
                true
            }
            Ok(ack) => {
                tracing::warn!(
                    outcome = ?ack.outcome,
                    reason = ?ack.reason_code,
                    "supervisor lease move release refused; this machine keeps the supervisor"
                );
                false
            }
            Err(error) => {
                tracing::warn!("supervisor lease move release not acknowledged; this machine keeps the supervisor: {error}");
                false
            }
        }
    }

    /// A failed move's hand-back. The relay reserves a move's released lease for this machine
    /// only, so the previous holder cannot take it back until the reservation lapses. This
    /// takes the reservation (an unforced acquire presenting `checkpoint`) and releases it at
    /// once reserved for `to`, recording `checkpoint`. Neither ack goes into the role machine,
    /// so this machine stays standby and its hub never starts on the checkpoint it failed to
    /// import; once the relay confirmed it granted the lease it pauses auto-acquire as after any
    /// release, until a query shows `to` (or another machine) holding the lease again. When
    /// this machine's own cadence already took the lease, the hub is stood down through a
    /// normal move release instead.
    ///
    /// A hand-back the relay never answered (the acquire, or every release after a grant) is
    /// not given up: it is retried on each tick ([`Self::retry_hand_back`]) until the relay
    /// answers it, so the previous holder is not left waiting out the grant's TTL plus grace.
    /// Returns whether the relay released to `to`.
    async fn hand_back(&self, to: String, checkpoint: Option<String>) -> bool {
        if self.state.handed_over() {
            return false;
        }
        if self.state.is_holder_now() {
            return self.release_to(to).await;
        }
        *self.hand_back.lock() = None;
        let step = self
            .hand_back_step(
                &to,
                checkpoint.as_deref(),
                None,
                HAND_BACK_RELEASE_ATTEMPTS,
                LEASE_CALL_TIMEOUT,
            )
            .await;
        if let HandBackStep::Unanswered { fence } = step {
            tracing::warn!("supervisor lease hand-back not confirmed by the relay; retrying it at the lease cadence");
            *self.hand_back.lock() = Some(PendingHandBack {
                to,
                checkpoint,
                fence,
                until: tokio::time::Instant::now() + HAND_BACK_RETRY_FOR,
            });
        }
        if step.granted() {
            self.pause_after_hand_back().await;
        }
        matches!(step, HandBackStep::Released)
    }

    /// The relay granted this machine the hand-back's lease and it gave it up: like after any
    /// release, its auto-acquire pauses, so its own cadence never takes the row back through the
    /// relay's own-row rule and runs a hub that lacks the checkpoint it failed to import. Only a
    /// confirmed grant pauses: a machine never granted anything must stay ready to take over,
    /// even when the previous holder later retakes its row at the fence it paused on.
    async fn pause_after_hand_back(&self) {
        self.feed_with(Event::ReleaseAcknowledged { moved: false }, true)
            .await;
    }

    /// One hand-back attempt: the acquire of the reservation (skipped when `granted` names the
    /// confirmed grant), then up to `release_attempts` releases of that fence reserved for `to`;
    /// each relay call gives up after `limit`.
    async fn hand_back_step(
        &self,
        to: &str,
        checkpoint: Option<&str>,
        granted: Option<u64>,
        release_attempts: usize,
        limit: Duration,
    ) -> HandBackStep {
        let call = |request: SupervisorLeaseRequest| async move {
            tokio::time::timeout(limit, self.call(request))
                .await
                .unwrap_or(Err(LeaseCallError::Timeout))
        };
        let fence = match granted {
            Some(fence) => fence,
            None => {
                let acquire =
                    SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
                        request_id: request_id(),
                        supervisor_id: None,
                        checkpoint_id: checkpoint.map(str::to_owned),
                        force: false,
                    });
                match call(acquire).await {
                    Ok(ack) if ack.outcome == SupervisorLeaseOutcome::Granted => {
                        match ack.fence.filter(|fence| *fence > 0) {
                            Some(fence) => fence,
                            None => return HandBackStep::Unanswered { fence: None },
                        }
                    }
                    Ok(ack) if ack.outcome == SupervisorLeaseOutcome::Unavailable => {
                        tracing::warn!(reason = ?ack.reason_code, "supervisor lease hand-back: the relay cannot grant the reservation now");
                        return HandBackStep::Unanswered { fence: None };
                    }
                    Ok(ack) => {
                        tracing::warn!(outcome = ?ack.outcome, reason = ?ack.reason_code, "supervisor lease hand-back: the reservation was not granted");
                        return HandBackStep::NotGranted;
                    }
                    Err(error) => {
                        tracing::warn!(
                            "supervisor lease hand-back: the reservation was not answered: {error}"
                        );
                        return HandBackStep::Unanswered { fence: None };
                    }
                }
            }
        };
        for _ in 0..release_attempts {
            let release = SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                request_id: request_id(),
                supervisor_id: None,
                fence,
                checkpoint_id: checkpoint.map(str::to_owned),
                reserved_for: Some(to.to_owned()),
            });
            match call(release).await {
                Ok(ack) if ack.outcome == SupervisorLeaseOutcome::Released => {
                    return HandBackStep::Released
                }
                Ok(ack) => {
                    tracing::warn!(outcome = ?ack.outcome, reason = ?ack.reason_code, "supervisor lease hand-back release refused");
                    return HandBackStep::ReleaseRefused;
                }
                Err(error) => {
                    tracing::warn!("supervisor lease hand-back release not acknowledged: {error}")
                }
            }
        }
        HandBackStep::Unanswered { fence: Some(fence) }
    }

    /// Retries an unconfirmed hand-back once (one release attempt, each call bounded by
    /// [`HAND_BACK_RETRY_CALL_TIMEOUT`]). It ends when the relay answers, when this machine runs
    /// the hub or was handed over, or once the hand-back's grant lapsed at the relay (`until`):
    /// the previous holder then retakes the lease through the checkpoint gate on its own (its
    /// final checkpoint is the one the row records). A retry that first confirms the grant
    /// pauses auto-acquire then; one that ends without a grant leaves it running.
    async fn retry_hand_back(&self) {
        let Some(pending) = self.hand_back.lock().clone() else {
            return;
        };
        if self.state.handed_over() || self.state.role().runs_hub() {
            *self.hand_back.lock() = None;
            return;
        }
        if tokio::time::Instant::now() >= pending.until {
            tracing::info!(
                "supervisor lease hand-back never confirmed; its grant has lapsed at the relay"
            );
            *self.hand_back.lock() = None;
            return;
        }
        let step = self
            .hand_back_step(
                &pending.to,
                pending.checkpoint.as_deref(),
                pending.fence,
                1,
                HAND_BACK_RETRY_CALL_TIMEOUT,
            )
            .await;
        if pending.fence.is_none() && step.granted() {
            self.pause_after_hand_back().await;
        }
        let next = match step {
            HandBackStep::Unanswered { fence } => Some(PendingHandBack {
                fence: fence.or(pending.fence),
                ..pending
            }),
            HandBackStep::Released => {
                tracing::info!("supervisor lease hand-back confirmed on retry");
                None
            }
            HandBackStep::NotGranted | HandBackStep::ReleaseRefused => None,
        };
        *self.hand_back.lock() = next;
    }

    /// Auto-promotion's condition, asked at the machine's acquire cadence (every renew period
    /// while standby): the relay's view of the lease goes into the checkpoint state, which
    /// allows the acquire only when the lease is free and records no checkpoint or this
    /// machine's newest one, or names this machine as its holder (the relay's own-row rule),
    /// and the owner has not stopped the hub here. A free lease recording a checkpoint this
    /// machine lacks has it pulled first ([`Self::sync_recorded`]). No answer: no acquire.
    ///
    /// An answer naming a live holder, or a move target another machine's reservation is held
    /// for, also goes into the role machine, so this standby (and its `hub status`) names the
    /// machine that holds the lease now or is about to, not the one it last learned of before a
    /// move. The returned actions (a persisted snapshot) run after it.
    async fn auto_acquire_allowed(&self) -> (bool, Vec<Action>) {
        if self.state.handed_over() {
            return (false, Vec::new());
        }
        let query = SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
            request_id: request_id(),
            supervisor_id: None,
            no_holder_reported: self.state.no_holder_delivered(),
        });
        match self.call(query).await {
            Ok(ack) => {
                self.state.note_ack(&ack);
                let me = &self.state.inner.machine_id;
                self.checkpoints.note_query(&ack, me);
                if self.sync_recorded(&ack).await {
                    self.checkpoints.note_query(&ack, me);
                }
                let ack = LeaseAck::from_wire(&ack);
                let names_holder = match &ack {
                    LeaseAck::Refused {
                        holder_machine_id: Some(_),
                        ..
                    } => true,
                    LeaseAck::Released {
                        reservation: Reservation::Live { target, .. },
                        ..
                    } => target != me,
                    _ => false,
                };
                let follow = if names_holder {
                    self.state.handle(Event::QueryAck { ack })
                } else {
                    Vec::new()
                };
                (self.checkpoints.may_auto_acquire(), follow)
            }
            Err(error) => {
                tracing::debug!("supervisor lease query failed: {error}");
                (false, Vec::new())
            }
        }
    }

    /// A free lease (`ack`) records a checkpoint this standby lacks and nothing else keeps it
    /// from promoting ([`CheckpointState::recorded_to_sync`]): pulls exactly that checkpoint
    /// from the row's last holder or another lease-capable account machine and makes it this
    /// machine's newest. True when it did; the relay's checkpoint rule then grants the acquire
    /// like any match, so fencing and the single writer are unchanged. A failed pull of the
    /// same checkpoint is not repeated within [`RECORDED_SYNC_RETRY`]. Never forced and never
    /// an older checkpoint: a lease nobody can match stays free and the no-holder alert says so.
    ///
    /// [`CheckpointState::recorded_to_sync`]: crate::supervisor_checkpoint::CheckpointState::recorded_to_sync
    async fn sync_recorded(&self, ack: &SupervisorLeaseAck) -> bool {
        let Some(sync) = self.recorded_sync.as_ref() else {
            return false;
        };
        let free = match ack.outcome {
            SupervisorLeaseOutcome::Released => true,
            SupervisorLeaseOutcome::Refused => {
                ack.reason_code.as_deref()
                    == Some(crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH)
            }
            _ => false,
        };
        if !free {
            return false;
        }
        let Some(recorded) = self.checkpoints.recorded_to_sync() else {
            return false;
        };
        let now = tokio::time::Instant::now();
        if self
            .sync_retry
            .lock()
            .as_ref()
            .is_some_and(|(failed, until)| *failed == recorded && now < *until)
        {
            return false;
        }
        let me = self.state.inner.machine_id.clone();
        let peers = self
            .state
            .lease_peers()
            .map(|peers| peers.capable)
            .unwrap_or_default();
        tracing::info!(checkpoint = %recorded, "the free supervisor lease records a checkpoint this standby lacks; pulling it");
        match sync
            .sync(&recorded, ack.holder_machine_id.clone(), peers, &me)
            .await
        {
            Some(stored) if stored.id == recorded => {
                *self.sync_retry.lock() = None;
                self.checkpoints.set_local(Some(stored));
                true
            }
            _ => {
                // The window opens when the pull gave up, not when it began: a pull that ran
                // longer than the window must not be repeated at once.
                let failed_at = tokio::time::Instant::now();
                *self.sync_retry.lock() = Some((recorded, failed_at + RECORDED_SYNC_RETRY));
                false
            }
        }
    }

    async fn persist(&self, snapshot: PersistedLease) {
        let Some(path) = self.lease_file.clone() else {
            return;
        };
        match ferryx_foundation::blocking::run_blocking(move || {
            Ok(write_persisted(&path, &snapshot))
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("supervisor lease state not saved: {error}"),
            Err(error) => tracing::warn!("supervisor lease state not saved: {}", error.message),
        }
    }

    /// True once per `ferryx hub lease reset-capability`: the marker is removed when seen.
    async fn consume_reset_marker(&self) -> bool {
        let Some(path) = self.lease_file.clone() else {
            return false;
        };
        let marker = path.with_file_name(RESET_CAPABILITY_MARKER);
        ferryx_foundation::blocking::run_blocking(move || Ok(std::fs::remove_file(marker).is_ok()))
            .await
            .unwrap_or(false)
    }
}

fn request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Names `supervisor_id` on any lease frame.
fn set_supervisor_id(request: &mut SupervisorLeaseRequest, supervisor_id: Option<String>) {
    let slot = match request {
        SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => &mut acquire.supervisor_id,
        SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => &mut renew.supervisor_id,
        SupervisorLeaseRequest::SupervisorLeaseRelease(release) => &mut release.supervisor_id,
        SupervisorLeaseRequest::SupervisorLeaseQuery(query) => &mut query.supervisor_id,
    };
    *slot = supervisor_id;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::supervisor_lease_role::RELAY_LEASE_UNSUPPORTED;
    use crate::remote::protocol::SupervisorLeaseOutcome;
    use ferryx_account::supervisor_lease as lease;
    use parking_lot::Mutex;
    use tokio::time::Instant;

    /// Full validity of a grant with the standard config: TTL 120s - 15s margin.
    const VALID_FOR: Duration = Duration::from_secs(105);

    /// Fake relay: records each request with its send instant and answers from a script.
    struct FakeRelay {
        capability: watch::Sender<Option<bool>>,
        sent: Mutex<Vec<(Instant, SupervisorLeaseRequest)>>,
        acquire: Mutex<Result<SupervisorLeaseOutcome, LeaseCallError>>,
        renew: Mutex<Result<SupervisorLeaseOutcome, LeaseCallError>>,
        /// What a release answers (`Released` by default).
        release: Mutex<Result<SupervisorLeaseOutcome, LeaseCallError>>,
        /// Fence an acquire answers with (renewals answer 7, the fence they renew).
        acquire_fence: Mutex<u64>,
        /// What a lease query answers (outcome, recorded checkpoint); `None` answers it like
        /// an acquire.
        query: Mutex<Option<(SupervisorLeaseOutcome, Option<String>)>>,
        /// The previous holder's remaining lease an acquire ack reports (a takeover).
        previous_expires: Mutex<Option<u64>>,
        delay: Duration,
    }

    impl FakeRelay {
        fn new(advertised: Option<bool>) -> Arc<Self> {
            Self::delayed(advertised, Duration::ZERO)
        }

        fn delayed(advertised: Option<bool>, delay: Duration) -> Arc<Self> {
            let (capability, _) = watch::channel(advertised);
            Arc::new(Self {
                capability,
                sent: Mutex::new(Vec::new()),
                acquire: Mutex::new(Ok(SupervisorLeaseOutcome::Granted)),
                renew: Mutex::new(Ok(SupervisorLeaseOutcome::Renewed)),
                release: Mutex::new(Ok(SupervisorLeaseOutcome::Released)),
                acquire_fence: Mutex::new(7),
                query: Mutex::new(None),
                previous_expires: Mutex::new(None),
                delay,
            })
        }

        fn first_send(&self) -> Instant {
            self.sent.lock().first().expect("a request was sent").0
        }

        fn renews(&self) -> usize {
            self.sent
                .lock()
                .iter()
                .filter(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseRenew(_)))
                .count()
        }

        fn acquires(&self) -> usize {
            self.sent
                .lock()
                .iter()
                .filter(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseAcquire(_)))
                .count()
        }

        fn queries(&self) -> usize {
            self.sent
                .lock()
                .iter()
                .filter(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseQuery(_)))
                .count()
        }
    }

    #[async_trait::async_trait]
    impl LeaseTransport for FakeRelay {
        fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
            self.capability.subscribe()
        }

        async fn call(
            &self,
            request: SupervisorLeaseRequest,
        ) -> Result<SupervisorLeaseAck, LeaseCallError> {
            let request_id = request.request_id().to_owned();
            let scripted_query = match request {
                SupervisorLeaseRequest::SupervisorLeaseQuery(_) => self.query.lock().clone(),
                _ => None,
            };
            if let Some((outcome, checkpoint_id)) = scripted_query {
                self.sent.lock().push((Instant::now(), request));
                return Ok(SupervisorLeaseAck {
                    request_id,
                    outcome,
                    fence: Some(7),
                    holder_machine_id: Some("mach-b".into()),
                    holder_label: Some("Laptop B".into()),
                    expires_in_secs: None,
                    previous_expires_in_secs: None,
                    checkpoint_id,
                    account_machine_count: Some(2),
                    reason_code: None,
                    lease_capable_machines: None,
                    account_lease_machines: None,
                    released: None,
                    no_holder: None,
                });
            }
            let fence = if matches!(request, SupervisorLeaseRequest::SupervisorLeaseAcquire(_)) {
                *self.acquire_fence.lock()
            } else {
                7
            };
            let previous_expires_in_secs =
                if matches!(request, SupervisorLeaseRequest::SupervisorLeaseAcquire(_)) {
                    *self.previous_expires.lock()
                } else {
                    None
                };
            let script = match request {
                SupervisorLeaseRequest::SupervisorLeaseRenew(_) => self.renew.lock().clone(),
                SupervisorLeaseRequest::SupervisorLeaseRelease(_) => self.release.lock().clone(),
                _ => self.acquire.lock().clone(),
            };
            self.sent.lock().push((Instant::now(), request));
            tokio::time::sleep(self.delay).await;
            let outcome = script?;
            let refused = outcome == SupervisorLeaseOutcome::Refused;
            let reason_code = match outcome {
                SupervisorLeaseOutcome::Refused => Some("LEASE_HELD".into()),
                SupervisorLeaseOutcome::Unavailable => Some("ACCOUNT_STORE_READ_ONLY".into()),
                _ => None,
            };
            Ok(SupervisorLeaseAck {
                request_id,
                outcome,
                fence: Some(fence),
                holder_machine_id: refused.then(|| "mach-b".into()),
                holder_label: refused.then(|| "Laptop B".into()),
                expires_in_secs: Some(120),
                previous_expires_in_secs,
                checkpoint_id: None,
                account_machine_count: Some(2),
                reason_code,
                lease_capable_machines: None,
                account_lease_machines: None,
                released: None,
                no_holder: None,
            })
        }
    }

    #[derive(Default)]
    struct FakeHub {
        events: Mutex<Vec<Option<StandDownReason>>>,
    }

    impl HubSwitch for FakeHub {
        fn start_hub(&self) {
            self.events.lock().push(None);
        }
        fn stop_hub(&self, reason: StandDownReason) {
            self.events.lock().push(Some(reason));
        }
    }

    /// Monotonic side follows Tokio's (paused) clock; the wall side adds a settable jump.
    fn test_clock() -> (LeaseClock, Arc<Mutex<Duration>>) {
        let start = Instant::now();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let jump = Arc::new(Mutex::new(Duration::ZERO));
        let reader = Arc::clone(&jump);
        let clock: LeaseClock = Arc::new(move || {
            let now = Instant::now();
            Now {
                mono: now.into_std(),
                wall: base + (now - start) + *reader.lock(),
            }
        });
        (clock, jump)
    }

    fn config(
        clock: LeaseClock,
        account: Option<&str>,
        lease_file: Option<PathBuf>,
    ) -> LeaseClientConfig {
        LeaseClientConfig {
            role: RoleConfig::default(),
            machine_id: "mach-a".into(),
            account: account.map(str::to_owned),
            lease_file,
            clock,
            handed_over: None,
            checkpoints: Arc::default(),
            resumed: None,
            recorded_sync: None,
            supervisor: SupervisorId::default(),
        }
    }

    /// The lease a predecessor hands over: `mach-a`, `fence`, deadline a full validity after
    /// the test clock's start.
    fn handed(fence: u64) -> SupervisorLeaseTransfer {
        SupervisorLeaseTransfer {
            machine_id: "mach-a".into(),
            fence,
            deadline_unix_ms: (1_700_000_000 + VALID_FOR.as_secs()) * 1000,
            supervisor_id: "default".into(),
        }
    }

    async fn wait_role(handle: &SupervisorLeaseHandle, wanted: impl Fn(&Role) -> bool) -> Role {
        let mut roles = handle.subscribe();
        let role = tokio::time::timeout(
            Duration::from_secs(600),
            roles.wait_for(|role| wanted(role)),
        )
        .await
        .expect("role reached in bounded (paused) time")
        .expect("lease client alive")
        .clone();
        role
    }

    #[tokio::test(start_paused = true)]
    async fn a_capable_relay_grants_holder_and_renewals_keep_it() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        assert_eq!(
            wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await,
            Role::Holder { fence: 7 }
        );
        assert_eq!(handle.current_fence(), 7);
        assert!(handle.is_holder_now());
        assert_eq!(handle.state().account().as_deref(), Some("acct"));
        assert!(
            handle.state().snapshot().lease_capable,
            "capability latched"
        );
        let first = relay.first_send();
        // Well past the first grant's deadline: only renewals can keep the role.
        tokio::time::sleep_until(first + VALID_FOR * 3).await;
        assert!(relay.renews() >= 3);
        assert!(handle.is_holder_now());
        assert_eq!(handle.state().role(), Role::Holder { fence: 7 });
        assert!(
            !hub.events.lock().iter().any(Option::is_some),
            "never stood down"
        );
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn missed_renewals_stand_down_exactly_at_the_deadline() {
        let relay = FakeRelay::new(Some(true));
        *relay.renew.lock() = Err(LeaseCallError::Timeout);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let deadline = relay.first_send() + VALID_FOR;
        tokio::time::sleep_until(deadline - Duration::from_secs(1)).await;
        assert!(handle.is_holder_now(), "one second before the deadline");
        tokio::time::sleep_until(deadline).await;
        assert!(
            !handle.is_holder_now(),
            "re-checked at use, exactly at the deadline"
        );
        wait_role(&handle, |r| *r == Role::standby_unknown()).await;
        assert!(hub
            .events
            .lock()
            .contains(&Some(StandDownReason::DeadlineReached)));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_handover_successor_renews_the_handed_fence_without_an_acquire() {
        let relay = FakeRelay::new(Some(true));
        // An acquire would be granted a new fence; only the handed-over one may be used.
        *relay.acquire_fence.lock() = 8;
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let mut successor = config(clock, Some("acct"), None);
        successor.handed_over = Some(handed(7));
        let (handle, task) =
            spawn_supervisor_lease_client(successor, Arc::clone(&relay), Arc::clone(&hub)).await;
        wait_role(&handle, Role::runs_hub).await;
        assert_eq!(
            handle.state().role(),
            Role::Holder { fence: 7 },
            "same fence as the predecessor"
        );
        assert!(handle.is_holder_now());
        assert!(matches!(
            relay.sent.lock().first(),
            Some((
                _,
                SupervisorLeaseRequest::SupervisorLeaseRenew(SupervisorLeaseRenew { fence: 7, .. })
            ))
        ));
        assert_eq!(relay.acquires(), 0, "no acquire, so no new fence");
        assert_eq!(
            *hub.events.lock(),
            vec![None],
            "hub started once, after the renew was granted"
        );
        task.abort();
    }

    /// Rolling handover on paused time: the predecessor renews until the commit decision, then
    /// sends nothing; the successor renews the same fence after booting. Every request renews
    /// the relay row, so the row never expires when no gap between requests reaches the TTL.
    #[tokio::test(start_paused = true)]
    async fn the_lease_crosses_a_handover_without_a_gap_and_the_predecessor_goes_quiet() {
        let ttl = Duration::from_secs(crate::account::supervisor_lease::TTL_SECS);
        let (clock, _) = test_clock();
        let old_relay = FakeRelay::new(Some(true));
        let (old, old_task) = spawn_supervisor_lease_client(
            config(clock.clone(), Some("acct"), None),
            Arc::clone(&old_relay),
            Arc::new(FakeHub::default()),
        )
        .await;
        wait_role(&old, |r| *r == Role::Holder { fence: 7 }).await;
        // The predecessor keeps renewing up to the commit.
        tokio::time::sleep(Duration::from_secs(50)).await;
        assert!(old_relay.renews() >= 2);

        let transfer = old
            .state()
            .freeze_for_handover()
            .expect("a held lease is handed over");
        assert_eq!(
            (transfer.machine_id.as_str(), transfer.fence),
            ("mach-a", 7)
        );
        let sent_at_commit = old_relay.sent.lock().len();

        // The successor finishes its handover start before its hub (and lease client) starts.
        tokio::time::sleep(Duration::from_secs(30)).await;
        let new_relay = FakeRelay::new(Some(true));
        *new_relay.acquire_fence.lock() = 8;
        let mut successor = config(clock, Some("acct"), None);
        successor.handed_over = Some(transfer);
        let (new, new_task) = spawn_supervisor_lease_client(
            successor,
            Arc::clone(&new_relay),
            Arc::new(FakeHub::default()),
        )
        .await;
        wait_role(&new, |r| *r == Role::Holder { fence: 7 }).await;
        tokio::time::sleep(ttl * 3).await;

        assert_eq!(
            old_relay.sent.lock().len(),
            sent_at_commit,
            "predecessor sent nothing after commit"
        );
        assert!(old.state().handed_over());
        assert!(new.is_holder_now());
        assert_eq!(new_relay.acquires(), 0);
        let mut sends: Vec<Instant> = old_relay.sent.lock().iter().map(|(at, _)| *at).collect();
        sends.extend(new_relay.sent.lock().iter().map(|(at, _)| *at));
        sends.sort();
        assert!(
            sends.windows(2).all(|pair| pair[1] - pair[0] < ttl),
            "relay row never expires"
        );
        old_task.abort();
        new_task.abort();
    }

    /// A client rebound to a replaced relay resumes the replaced client's live grant: it is
    /// Holder on the same fence from the start (no stand-down while the new relay connects)
    /// and renews that fence, never acquiring a new one, once the new relay's session is up.
    #[tokio::test(start_paused = true)]
    async fn a_rebound_client_keeps_the_live_grant_and_renews_its_fence() {
        let (clock, _) = test_clock();
        let old_relay = FakeRelay::new(Some(true));
        let (old, old_task) = spawn_supervisor_lease_client(
            config(clock.clone(), Some("acct"), None),
            Arc::clone(&old_relay),
            Arc::new(FakeHub::default()),
        )
        .await;
        wait_role(&old, |r| *r == Role::Holder { fence: 7 }).await;
        let grant = old.state().live_grant().expect("a held grant");
        assert_eq!(grant.fence, 7);
        old_task.abort();

        // The replacement relay is not connected yet.
        let new_relay = FakeRelay::new(None);
        *new_relay.acquire_fence.lock() = 8;
        let hub = Arc::new(FakeHub::default());
        let mut rebound = config(clock, Some("acct"), None);
        rebound.resumed = Some(grant);
        let (new, new_task) =
            spawn_supervisor_lease_client(rebound, Arc::clone(&new_relay), Arc::clone(&hub)).await;
        assert_eq!(
            new.state().role(),
            Role::Holder { fence: 7 },
            "holder from the start"
        );
        assert!(new.is_holder_now());
        assert_eq!(
            new.state().live_grant(),
            Some(grant),
            "the grant's deadline carried over"
        );
        // Past the boot-unreachable window: still holder on the carried grant.
        tokio::time::sleep(BOOT_UNREACHABLE_AFTER + Duration::from_secs(1)).await;
        assert!(new.is_holder_now());
        new_relay.capability.send_replace(Some(true));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(new_relay.renews() >= 1, "the carried fence is renewed");
        assert_eq!(new_relay.acquires(), 0, "no acquire, so no new fence");
        assert_eq!(new.state().role(), Role::Holder { fence: 7 });
        assert!(
            !hub.events.lock().iter().any(Option::is_some),
            "never stood down"
        );
        new_task.abort();
    }

    #[test]
    fn a_handed_lease_is_adopted_only_for_this_machine_before_its_deadline() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let default = SupervisorId::default();
        let adopted =
            adopt_handed_lease(None, Some(&handed(7)), "mach-a", &default, now).expect("adopted");
        assert_eq!(
            (adopted.last_role, adopted.last_fence),
            (LastRole::Holder, 7)
        );
        assert_eq!(adopted.holder_machine_id.as_deref(), Some("mach-a"));
        assert!(adopted.lease_capable);

        let persisted = PersistedLease {
            account_machine_count: Some(2),
            ..Default::default()
        };
        let foreign = adopt_handed_lease(
            Some(persisted.clone()),
            Some(&handed(7)),
            "mach-b",
            &default,
            now,
        );
        assert_eq!(
            foreign,
            Some(persisted.clone()),
            "another machine's lease is not adopted"
        );
        let late = now + VALID_FOR;
        assert_eq!(
            adopt_handed_lease(
                Some(persisted.clone()),
                Some(&handed(7)),
                "mach-a",
                &default,
                late
            ),
            Some(persisted.clone())
        );
        assert_eq!(
            adopt_handed_lease(None, Some(&handed(0)), "mach-a", &default, now),
            None
        );
        // A transfer of another bot (the predecessor hosted `default`, this daemon hosts
        // `work`) is never adopted: `work` boots from its own lease file.
        let work = SupervisorId::parse("work").unwrap();
        assert_eq!(
            adopt_handed_lease(
                Some(persisted.clone()),
                Some(&handed(7)),
                "mach-a",
                &work,
                now
            ),
            Some(persisted)
        );
        // A record written before bots existed names no bot and is `default`'s.
        let legacy: SupervisorLeaseTransfer = serde_json::from_value(serde_json::json!({
            "machineId": "mach-a",
            "fence": 7,
            "deadlineUnixMs": handed(7).deadline_unix_ms,
        }))
        .unwrap();
        assert_eq!(legacy, handed(7));
        assert!(adopt_handed_lease(None, Some(&legacy), "mach-a", &work, now).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn freezing_hands_nothing_over_unless_the_lease_is_held() {
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, None, None),
            FakeRelay::new(Some(true)),
            Arc::new(FakeHub::default()),
        )
        .await;
        assert_eq!(handle.state().role(), Role::Holder { fence: 0 });
        assert_eq!(
            handle.state().freeze_for_handover(),
            None,
            "fence 0 is nothing to hand over"
        );
        handle.state().thaw_after_failed_handover();
        assert!(!handle.state().handed_over());
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_counts_from_the_send_time_of_a_delayed_ack() {
        let relay = FakeRelay::delayed(Some(true), Duration::from_secs(10));
        *relay.renew.lock() = Err(LeaseCallError::Timeout);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let sent = relay.first_send();
        assert_eq!(
            Instant::now() - sent,
            Duration::from_secs(10),
            "ack arrived 10s after send"
        );
        tokio::time::sleep_until(sent + VALID_FOR - Duration::from_secs(1)).await;
        assert!(handle.is_holder_now());
        tokio::time::sleep_until(sent + VALID_FOR).await;
        assert!(
            !handle.is_holder_now(),
            "deadline is send + TTL - margin, not ack + TTL - margin"
        );
        task.abort();
    }

    /// The driver sleeps until the machine's next deadline instead of ticking every second, and
    /// the holder's renewals still go out on cadence, each before the grant would lapse.
    #[tokio::test(start_paused = true)]
    async fn a_holder_renews_before_its_deadline_without_a_one_second_tick() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted: LeaseClock = {
            let reads = Arc::clone(&reads);
            Arc::new(move || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                clock()
            })
        };
        let (handle, task) = spawn_supervisor_lease_client(
            config(counted, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let first = relay.first_send();
        let before = reads.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep_until(first + VALID_FOR - Duration::from_secs(1)).await;
        let woke = reads.load(std::sync::atomic::Ordering::SeqCst) - before;
        assert!(handle.is_holder_now(), "renewed before the grant lapsed");
        let sends: Vec<Instant> = relay.sent.lock().iter().map(|(at, _)| *at).collect();
        for pair in sends.windows(2) {
            assert_eq!(
                pair[1] - pair[0],
                Duration::from_secs(lease::RENEW_SECS),
                "one request per renew cadence"
            );
        }
        assert_eq!(
            relay.renews() as u64,
            (VALID_FOR.as_secs() - 1) / lease::RENEW_SECS
        );
        // A one-second tick would read the clock at least 104 times in this window.
        assert!(woke < 60, "the client woke {woke} times");
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_jump_ends_holder_before_the_next_tick() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, jump) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        // Sleep/wake: one hour of wall time with no monotonic advance.
        *jump.lock() = Duration::from_secs(3600);
        assert!(!handle.is_holder_now());
        assert!(!handle.state().may_act_now());
        task.abort();
    }

    /// The acceptance case for holder-only side effects: the wall clock jumps past the lease
    /// deadline and no tick runs. A queued chat reply is not posted (it stays queued) and a
    /// goal settle is held, because each side effect re-checks the lease right before it.
    /// The client is stopped before the jump: on paused time the runtime auto-advances while
    /// sqlx waits on its worker thread, and a tick would renew the lease (a renew the relay
    /// grants makes this machine the holder again). Only the re-check at use is left to deny.
    /// Time is resumed once the client is gone: on paused time that same auto-advance runs
    /// out sqlx's pool acquire timeout while SQLite opens (slow on Windows), and with no
    /// client left, real time can no longer renew anything.
    /// The reply goes to a fake transport, so a post that skipped the check would be seen.
    #[tokio::test(start_paused = true)]
    async fn past_the_deadline_without_a_tick_a_reply_stays_queued_and_no_goal_settles() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, jump) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        task.abort();
        assert!(
            task.await.unwrap_err().is_cancelled(),
            "no tick can run from here on"
        );
        tokio::time::resume();
        let state = handle.state().clone();
        let gate: ferryx_hub::holder::HolderGate = Arc::new(move || state.may_act_now());
        assert!(gate(), "the holder may act before the jump");
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let session = ferryx_hub::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "C1",
            None::<String>,
            "U1",
        );
        let transport = Arc::new(FakeChat::default());
        *jump.lock() = VALID_FOR * 2;
        let work = ferryx_hub::holder::scope(gate, async {
            let id = ferryx_hub::chat::reply::chat_reply(&pool, &session, "done", None)
                .await
                .unwrap();
            let delivered =
                ferryx_hub::chat::reply::deliver_stored(&pool, id, &session.storage_key(), "done")
                    .await
                    .unwrap();
            assert!(!delivered, "a standby posts nothing");
            let settle = ferryx_hub::supervisor::receipts::record_pty_settle(
                &pool,
                &ferryx_hub::supervisor::SupervisorRuntime::new(),
                "local",
                "pane-1",
                "i1",
                1,
            )
            .await;
            (
                ferryx_hub::chat::reply::pending(&pool).await.unwrap(),
                settle,
            )
        });
        let (queued, settle) =
            ferryx_hub::chat::reply::with_transport(transport.clone(), work).await;
        assert_eq!(queued.len(), 1, "the reply stays queued for the holder");
        assert_eq!(
            *transport.sent.lock(),
            0,
            "nothing reached the chat transport"
        );
        assert_eq!(
            settle.unwrap_err().code(),
            ferryx_hub::holder::SUPERVISOR_STANDBY
        );
    }

    /// Chat transport that counts what it was asked to post.
    #[derive(Default)]
    struct FakeChat {
        sent: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl ferryx_hub::chat::router::Outbound for FakeChat {
        async fn send(
            &self,
            _session: &ferryx_hub::chat::session::SessionKey,
            _text: &str,
        ) -> ferryx_hub::error::Result<()> {
            *self.sent.lock() += 1;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_takeover_ack_delays_slack_until_the_old_deadline_plus_five_seconds() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        assert_eq!(
            handle.state().takeover_wait(),
            Duration::ZERO,
            "no takeover, no wait"
        );
        let ack = SupervisorLeaseAck {
            request_id: "r".into(),
            outcome: SupervisorLeaseOutcome::Granted,
            fence: Some(8),
            holder_machine_id: None,
            holder_label: None,
            expires_in_secs: Some(120),
            previous_expires_in_secs: Some(90),
            checkpoint_id: None,
            account_machine_count: Some(2),
            reason_code: None,
            lease_capable_machines: None,
            account_lease_machines: None,
            released: None,
            no_holder: None,
        };
        handle.state().note_acquire_ack(&ack);
        assert_eq!(handle.state().takeover_wait(), Duration::from_secs(95));
        tokio::time::advance(Duration::from_secs(94)).await;
        assert_eq!(
            handle.state().takeover_wait(),
            Duration::from_secs(1),
            "still inside the old lease"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(handle.state().takeover_wait(), Duration::ZERO);
        task.abort();
    }

    /// The driver records the takeover a relay acquire ack reports: the grant that displaced
    /// another holder (`previous_expires_in_secs`) starts the Slack wait, through the real
    /// acquire path rather than a direct `note_acquire_ack`.
    #[tokio::test(start_paused = true)]
    async fn a_granted_takeover_ack_from_the_relay_starts_the_takeover_wait() {
        let relay = FakeRelay::new(Some(true));
        *relay.previous_expires.lock() = Some(90);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let wait = handle.state().takeover_wait();
        assert!(
            wait > Duration::from_secs(90),
            "the old deadline plus the margin: {wait:?}"
        );
        assert!(wait <= Duration::from_secs(95), "{wait:?}");
        task.abort();
    }

    /// Only a granted acquire starts the takeover wait: a refusal carrying the holder's
    /// remaining lease does not.
    #[tokio::test(start_paused = true)]
    async fn a_refused_acquire_ack_does_not_start_a_takeover_wait() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let refused = SupervisorLeaseAck {
            request_id: "r".into(),
            outcome: SupervisorLeaseOutcome::Refused,
            fence: Some(8),
            holder_machine_id: Some("mach-b".into()),
            holder_label: Some("Laptop B".into()),
            expires_in_secs: None,
            previous_expires_in_secs: Some(90),
            checkpoint_id: None,
            account_machine_count: Some(2),
            reason_code: None,
            lease_capable_machines: None,
            account_lease_machines: None,
            released: None,
            no_holder: None,
        };
        handle.state().note_acquire_ack(&refused);
        assert_eq!(
            handle.state().takeover_wait(),
            Duration::ZERO,
            "a refusal starts no wait"
        );
        task.abort();
    }

    /// The lease-capable machines of the newest ack that carries them are kept with the
    /// account machine count; an ack from a relay without the field leaves them as they were.
    #[tokio::test(start_paused = true)]
    async fn the_state_keeps_the_lease_capable_machines_of_the_newest_ack_carrying_them() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        assert_eq!(
            handle.state().lease_peers(),
            None,
            "the fake relay predates the field"
        );
        let ack = |capable: Option<Vec<String>>| SupervisorLeaseAck {
            request_id: "q".into(),
            outcome: SupervisorLeaseOutcome::Granted,
            fence: Some(7),
            holder_machine_id: None,
            holder_label: None,
            expires_in_secs: None,
            previous_expires_in_secs: None,
            checkpoint_id: None,
            account_machine_count: Some(3),
            reason_code: None,
            lease_capable_machines: capable,
            account_lease_machines: None,
            released: None,
            no_holder: None,
        };
        handle
            .state()
            .note_lease_peers(&ack(Some(vec!["mach-a".into()])));
        let expected = LeasePeers {
            capable: vec!["mach-a".into()],
            speaking: None,
            account_machine_count: Some(3),
        };
        assert_eq!(handle.state().lease_peers(), Some(expected.clone()));
        handle.state().note_lease_peers(&ack(None));
        assert_eq!(handle.state().lease_peers(), Some(expected));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_acquire_is_standby_with_the_holder_label() {
        let relay = FakeRelay::new(Some(true));
        *relay.acquire.lock() = Ok(SupervisorLeaseOutcome::Refused);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        let role = wait_role(&handle, |r| {
            matches!(
                r,
                Role::Standby {
                    holder_label: Some(_),
                    ..
                }
            )
        })
        .await;
        assert_eq!(
            role,
            Role::Standby {
                holder_machine_id: Some("mach-b".into()),
                holder_label: Some("Laptop B".into()),
                fence: Some(7),
            }
        );
        assert!(!handle.is_holder_now());
        assert_eq!(handle.current_fence(), 0);
        assert!(hub.events.lock().contains(&Some(StandDownReason::Refused)));
        // Refusal is retried at the renew cadence, not in a tight loop.
        let sent_before = relay.sent.lock().len();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(relay.sent.lock().len() <= sent_before + 1);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_without_the_capability_keeps_holder_fence_zero() {
        let relay = FakeRelay::new(Some(false));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(handle.state().role(), Role::Holder { fence: 0 });
        assert!(handle.is_holder_now());
        assert!(
            !handle.state().snapshot().lease_capable,
            "an incapable relay never latches the capability"
        );
        assert!(
            relay.sent.lock().is_empty(),
            "no lease traffic to an incapable relay"
        );
        assert_eq!(*hub.events.lock(), vec![None], "hub started once at boot");
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_account_less_daemon_is_holder_fence_zero_even_on_a_capable_relay() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) =
            spawn_supervisor_lease_client(config(clock, None, None), Arc::clone(&relay), hub).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(handle.state().role(), Role::Holder { fence: 0 });
        assert!(relay.sent.lock().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn capability_seen_then_missing_is_unleased_with_the_reset_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        write_persisted(
            &path,
            &PersistedLease {
                lease_capable: true,
                ..Default::default()
            },
        )
        .unwrap();
        let relay = FakeRelay::new(Some(false));
        let hub = Arc::new(FakeHub::default());
        let (handle, task) = spawn_supervisor_lease_client(
            config(system_clock(), Some("acct"), Some(path.clone())),
            Arc::clone(&relay),
            hub,
        )
        .await;
        let role = wait_role(&handle, |r| matches!(r, Role::Unleased { .. })).await;
        assert_eq!(
            role,
            Role::Unleased {
                reason: RELAY_LEASE_UNSUPPORTED.into()
            }
        );
        assert!(!handle.is_holder_now());
        assert!(handle
            .state()
            .status_hint()
            .is_some_and(|hint| hint.contains("reset-capability")));
        // The CLI clears the latch; the running client picks the marker up on its next tick.
        reset_capability_latch(&path).unwrap();
        let role = wait_role(&handle, |r| *r == Role::Holder { fence: 0 }).await;
        assert_eq!(role, Role::Holder { fence: 0 });
        assert!(
            !dir.path().join(RESET_CAPABILITY_MARKER).exists(),
            "marker consumed"
        );
        assert!(!read_persisted(&path).unwrap().lease_capable);
        task.abort();
    }

    #[tokio::test]
    async fn a_grant_is_persisted_with_the_account_machine_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (handle, task) = spawn_supervisor_lease_client(
            config(system_clock(), Some("acct"), Some(path.clone())),
            Arc::clone(&relay),
            hub,
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        // A command round trip orders after the persist that preceded the published role.
        handle.acquire(false).await;
        let persisted = read_persisted(&path).expect("lease file written");
        assert_eq!(persisted.last_role, LastRole::Holder);
        assert_eq!(persisted.last_fence, 7);
        assert_eq!(persisted.account_machine_count, Some(2));
        assert_eq!(persisted.holder_machine_id.as_deref(), Some("mach-a"));
        assert!(persisted.lease_capable);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn release_sends_the_fence_and_stands_down() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        assert_eq!(handle.release().await, Some(Role::standby_unknown()));
        assert!(relay.sent.lock().iter().any(|(_, r)| matches!(
            r,
            SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease { fence: 7, .. })
        )));
        assert!(hub.events.lock().contains(&Some(StandDownReason::Released)));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_relay_at_boot_is_provisional_for_a_single_machine_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        let single = PersistedLease {
            last_role: LastRole::Holder,
            last_fence: 4,
            account_machine_count: Some(1),
            holder_machine_id: Some("mach-a".into()),
            lease_capable: true,
        };
        write_persisted(&path, &single).unwrap();
        let relay = FakeRelay::new(None);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), Some(path)),
            relay,
            Arc::clone(&hub),
        )
        .await;
        assert_eq!(handle.state().role(), Role::standby_unknown());
        wait_role(&handle, |r| *r == Role::Provisional).await;
        assert!(handle.state().may_act_now());
        assert!(
            !handle.is_holder_now(),
            "provisional is not a strict holder"
        );
        assert_eq!(*hub.events.lock(), vec![None]);
        task.abort();
    }

    #[test]
    fn reset_capability_clears_the_latch_and_leaves_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        let latched = PersistedLease {
            lease_capable: true,
            account_machine_count: Some(3),
            ..Default::default()
        };
        write_persisted(&path, &latched).unwrap();
        reset_capability_latch(&path).unwrap();
        let lease = read_persisted(&path).unwrap();
        assert!(!lease.lease_capable);
        assert_eq!(lease.account_machine_count, Some(3));
        assert!(dir.path().join(RESET_CAPABILITY_MARKER).exists());
    }

    /// Lease state on a clock the test sets: both clocks at `base + secs`.
    fn state_at(
        account: Option<&str>,
        persisted: Option<PersistedLease>,
    ) -> (SupervisorLeaseState, Arc<Mutex<u64>>) {
        let base = Now {
            mono: std::time::Instant::now(),
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        };
        let secs = Arc::new(Mutex::new(0_u64));
        let reader = Arc::clone(&secs);
        let clock: LeaseClock = Arc::new(move || {
            let offset = Duration::from_secs(*reader.lock());
            Now {
                mono: base.mono + offset,
                wall: base.wall + offset,
            }
        });
        let (machine, _) = RoleMachine::new(
            RoleConfig::default(),
            "mach-a",
            account.is_some(),
            persisted,
            clock(),
        );
        let state = SupervisorLeaseState::new(
            account.map(str::to_owned),
            "mach-a".into(),
            SupervisorId::default(),
            VALID_FOR,
            machine,
            clock,
            None,
            Arc::default(),
        );
        (state, secs)
    }

    #[test]
    fn a_fence_source_past_its_deadline_refuses_the_send() {
        use crate::agent_control::fence::{
            stamp, FenceRefusal, SupervisorFence, SupervisorFenceSource,
        };
        let latched = PersistedLease {
            last_role: LastRole::Standby,
            lease_capable: true,
            ..Default::default()
        };
        let (state, secs) = state_at(Some("acct"), Some(latched));
        state.handle(Event::SessionOpened {
            lease_capable: true,
        });
        let sent_at = (state.inner.clock)();
        state.handle(Event::AcquireAck {
            sent_at,
            ack: LeaseAck::Granted {
                fence: 5,
                account_machine_count: Some(2),
            },
        });
        let source: &dyn SupervisorFenceSource = &state;
        assert!(source.is_holder_now());
        assert_eq!(
            stamp(Some(source)),
            Ok(Some(SupervisorFence::new("acct", 5)))
        );
        // Past send + TTL - margin with no tick fed since: the source answers from the clocks.
        *secs.lock() = VALID_FOR.as_secs();
        assert!(!source.is_holder_now());
        assert_eq!(stamp(Some(source)), Err(FenceRefusal::NotHolder));
        assert_eq!(
            state.role(),
            Role::Holder { fence: 5 },
            "no tick ran; the role is not what refused"
        );
    }

    /// The fence push the hub runtime wires (`DaemonFencePush`) as seen from one lease state:
    /// stamps against it, records pushes and forwards a stand-down to it.
    struct StatePush {
        state: SupervisorLeaseState,
        pushed: Mutex<Vec<u64>>,
    }

    #[async_trait::async_trait]
    impl ferryx_hub::supervisor::fence_gate::FencePush for StatePush {
        async fn hosts(&self) -> Vec<String> {
            vec!["paired-1".into()]
        }

        async fn push_fence(&self, _host_id: Option<&str>) -> Result<(), String> {
            use crate::agent_control::fence::{stamp, SupervisorFenceSource};
            match stamp(Some(&self.state as &dyn SupervisorFenceSource)) {
                Ok(Some(fence)) => {
                    self.pushed.lock().push(fence.fence);
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(refusal) => Err(format!("{} {}", refusal.code(), refusal.message())),
            }
        }

        fn stand_down(&self) {
            crate::agent_control::fence::SupervisorFenceSource::stand_down(&self.state);
        }

        fn unfenced_now(&self) -> bool {
            use crate::agent_control::fence::{stamp, SupervisorFenceSource};
            matches!(
                stamp(Some(&self.state as &dyn SupervisorFenceSource)),
                Ok(None)
            )
        }
    }

    fn releases(relay: &FakeRelay) -> usize {
        relay
            .sent
            .lock()
            .iter()
            .filter(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseRelease(_)))
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_provisional_boot_pushes_unfenced_and_never_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        let single = PersistedLease {
            last_role: LastRole::Holder,
            last_fence: 4,
            account_machine_count: Some(1),
            holder_machine_id: Some("mach-a".into()),
            lease_capable: true,
        };
        write_persisted(&path, &single).unwrap();
        let relay = FakeRelay::new(None);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), Some(path)),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Provisional).await;
        let push = Arc::new(StatePush {
            state: handle.state().clone(),
            pushed: Mutex::new(Vec::new()),
        });
        let gate = ferryx_hub::supervisor::fence_gate::FenceGate::new(push.clone());

        gate.push_on_start().await;
        assert_eq!(
            crate::agent_control::fence::stamp(Some(
                handle.state() as &dyn crate::agent_control::fence::SupervisorFenceSource
            )),
            Ok(None),
            "a provisional hub sends unfenced"
        );
        assert!(
            gate.ensure(Some("paired-1")).await.is_ok(),
            "provisional dispatch is not blocked"
        );
        assert!(gate.unreachable_hosts().is_empty());
        assert!(
            push.pushed.lock().is_empty(),
            "no fence to push before a grant"
        );
        tokio::time::sleep(VALID_FOR * 2).await;
        assert!(!gate.stood_down());
        assert_eq!(handle.state().role(), Role::Provisional, "never released");
        assert_eq!(releases(&relay), 0);
        assert_eq!(
            *hub.events.lock(),
            vec![None],
            "hub started once, never stopped"
        );
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_jump_then_dispatch_waits_without_releasing_the_lease() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, jump) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        let push = Arc::new(StatePush {
            state: handle.state().clone(),
            pushed: Mutex::new(Vec::new()),
        });
        let gate = ferryx_hub::supervisor::fence_gate::FenceGate::new(push.clone());
        gate.push_on_start().await;
        assert_eq!(
            *push.pushed.lock(),
            vec![7, 7],
            "own daemon and the paired host"
        );

        // Sleep/wake right before a dispatch, no tick yet: the send is refused as not holder.
        *jump.lock() = Duration::from_secs(3600);
        let refused = crate::agent_control::fence::stamp(Some(
            handle.state() as &dyn crate::agent_control::fence::SupervisorFenceSource
        ))
        .unwrap_err();
        assert_eq!(
            refused.code(),
            ferryx_hub::agent_control::SUPERVISOR_NOT_HOLDER
        );
        let fresh = ferryx_hub::supervisor::fence_gate::FenceGate::new(push.clone());
        let why = fresh.ensure(None).await.unwrap_err();
        assert!(
            why.starts_with(ferryx_hub::agent_control::SUPERVISOR_NOT_HOLDER),
            "{why}"
        );
        assert!(
            !fresh.stood_down() && !gate.stood_down(),
            "nothing stands down"
        );

        // The jump is renewed through and the lease is held again; nothing was released.
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        tokio::time::sleep(VALID_FOR * 2).await;
        assert!(handle.is_holder_now());
        assert_eq!(releases(&relay), 0, "the lease was never released");
        assert!(
            fresh.ensure(None).await.is_ok(),
            "the waiting dispatch goes out once held"
        );
        assert!(!hub.events.lock().contains(&Some(StandDownReason::Released)));
        task.abort();
    }

    #[tokio::test]
    async fn a_reset_capability_latch_keeps_dispatching_unfenced_past_a_stored_maximum() {
        use crate::agent_control::fence::{
            stamp, FenceRatchet, SupervisorFence, SupervisorFenceSource,
        };
        let reset = PersistedLease {
            last_role: LastRole::Holder,
            last_fence: 0,
            account_machine_count: Some(2),
            holder_machine_id: None,
            lease_capable: false,
        };
        let (state, _) = state_at(Some("acct"), Some(reset));
        assert_eq!(state.role(), Role::Holder { fence: 0 });
        let ratchet = FenceRatchet::load(None);
        ratchet
            .admit(&SupervisorFence::new("acct", 9))
            .await
            .unwrap();
        // Unfenced: the daemon's stored maximum of 9 cannot refuse it.
        assert_eq!(stamp(Some(&state as &dyn SupervisorFenceSource)), Ok(None));
        assert_eq!(ratchet.max_for("acct").await, 9);
    }

    #[test]
    fn an_unreadable_lease_file_is_standby_never_holder_fence_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        assert_eq!(
            read_persisted(&path),
            None,
            "a missing file is a fresh install"
        );
        std::fs::write(&path, b"{ truncated").unwrap();
        let read = read_persisted(&path).expect("an unreadable file is not a missing one");
        assert!(read.lease_capable);
        assert_eq!((read.last_role, read.last_fence), (LastRole::Standby, 0));
        let (state, _) = state_at(Some("acct"), Some(read.clone()));
        assert_eq!(
            state.role(),
            Role::standby_unknown(),
            "enrolled: standby, hub not started"
        );
        assert_eq!(state.current_fence(), 0);
        // Without an enrollment there is no lease to arbitrate: today's unleased holder.
        let (unenrolled, _) = state_at(None, Some(read));
        assert_eq!(unenrolled.role(), Role::Holder { fence: 0 });
    }

    #[tokio::test]
    async fn a_corrupt_lease_file_boots_an_enrolled_daemon_as_standby() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEASE_FILE);
        std::fs::write(&path, b"not json").unwrap();
        let loaded = load_persisted(Some(path))
            .await
            .expect("read as unreadable, not missing");
        assert!(loaded.lease_capable);
        assert_eq!(loaded.last_role, LastRole::Standby);
    }

    /// A relay answer showing the lease free (released, no reservation).
    fn free_ack(holder: &str) -> SupervisorLeaseAck {
        SupervisorLeaseAck {
            request_id: "q".into(),
            outcome: SupervisorLeaseOutcome::Released,
            fence: Some(3),
            holder_machine_id: Some(holder.into()),
            holder_label: None,
            expires_in_secs: None,
            previous_expires_in_secs: None,
            checkpoint_id: None,
            account_machine_count: Some(2),
            reason_code: None,
            lease_capable_machines: None,
            account_lease_machines: None,
            released: None,
            no_holder: None,
        }
    }

    /// Status reads: how long the relay has shown the lease free, then the grant's time left.
    /// A standby that has no relay answer yet, or whose session closed, counts no span: it
    /// knows nothing about the account, and status reports the lease unavailable instead.
    #[test]
    fn status_reads_how_long_no_holder_is_known_and_the_grant_time_left() {
        let latched = PersistedLease {
            last_role: LastRole::Standby,
            lease_capable: true,
            ..Default::default()
        };
        let (state, secs) = state_at(Some("acct"), Some(latched));
        assert_eq!(state.no_holder_for(), None, "no relay answer yet");
        assert_eq!(state.unavailable(), None, "the boot wait still runs");
        assert_eq!(state.lease_expires_in(), 0);

        state.handle(Event::SessionOpened {
            lease_capable: true,
        });
        state.note_ack(&free_ack("mach-b"));
        assert_eq!(state.no_holder_for(), Some(Duration::ZERO));
        *secs.lock() = 30;
        assert_eq!(state.no_holder_for(), Some(Duration::from_secs(30)));

        // The session drops: the relay's last word no longer counts.
        state.handle(Event::SessionClosed);
        assert_eq!(state.no_holder_for(), None);
        assert_eq!(
            state.unavailable().map(|(code, _)| code),
            Some(LEASE_RELAY_SESSION_DOWN)
        );
        *secs.lock() = 30 + 10 * NO_HOLDER_ALERT_AFTER.as_secs();
        state.refresh_no_holder();
        assert_eq!(state.no_holder_for(), None);
        assert!(
            !state.no_holder_alert(),
            "an unreachable relay never alerts"
        );
        state.note_ack(&free_ack("mach-b"));
        assert_eq!(state.no_holder_for(), None, "a late answer after the close");

        state.handle(Event::SessionOpened {
            lease_capable: true,
        });
        assert_eq!(state.unavailable(), None);
        let sent_at = (state.inner.clock)();
        state.handle(Event::AcquireAck {
            sent_at,
            ack: LeaseAck::Granted {
                fence: 5,
                account_machine_count: Some(2),
            },
        });

        assert_eq!(state.role(), Role::Holder { fence: 5 });
        assert_eq!(state.no_holder_for(), None);
        let granted_at = *secs.lock();
        assert_eq!(state.lease_expires_in(), VALID_FOR.as_secs());
        *secs.lock() = granted_at + 40;
        assert_eq!(state.lease_expires_in(), VALID_FOR.as_secs() - 40);
        // A holder whose session drops still runs on its grant: nothing is unavailable yet.
        state.handle(Event::SessionClosed);
        assert_eq!(state.unavailable(), None);
    }

    /// The no-holder reporter order: lease-capable machines by id, the free row's last holder
    /// last, the same on every machine. Without the relay's list every machine is first. The
    /// relay's record of the span's reporter decides over the order.
    #[test]
    fn the_reporter_order_puts_the_free_rows_last_holder_last() {
        let latched = PersistedLease {
            last_role: LastRole::Standby,
            lease_capable: true,
            ..Default::default()
        };
        let (state, _) = state_at(Some("acct"), Some(latched));
        assert_eq!(state.reporter_rank(), 0);
        let mut free = free_ack("mach-0");
        free.lease_capable_machines = Some(vec!["mach-0".into(), "mach-b".into()]);
        state.handle(Event::SessionOpened {
            lease_capable: true,
        });
        state.note_ack(&free);
        // mach-a joins the list it was not on yet; mach-0 released the lease and goes last.
        assert_eq!(state.reporter_rank(), 0);
        free.holder_machine_id = Some("mach-b".into());
        state.note_ack(&free);
        assert_eq!(state.reporter_rank(), 1, "behind mach-0");
        assert_eq!(
            state.alert_after(),
            None,
            "a relay without the span record: only the first reports"
        );
        let me = state.inner.machine_id.clone();
        let span = |reported_by: Option<&str>| {
            let mut ack = free.clone();
            ack.no_holder = Some(crate::remote::protocol::SupervisorLeaseNoHolder {
                free_for_secs: Some(0),
                since: Some(1),
                fence: Some(3),
                reported_by: reported_by.map(str::to_owned),
            });
            ack
        };
        state.note_ack(&span(None));
        assert_eq!(
            state.alert_after(),
            Some(NO_HOLDER_ALERT_AFTER + NO_HOLDER_REPORTER_FALLBACK),
            "nobody reported yet: after the fallback"
        );
        state.note_ack(&span(Some("mach-0")));
        assert_eq!(state.alert_after(), None, "another machine reported it");
        state.note_ack(&span(Some(&me)));
        assert_eq!(
            state.alert_after(),
            Some(Duration::ZERO),
            "this machine reported it before"
        );
        state.inner.checkpoints.set_hub_stopped(true);
        assert_eq!(
            state.alert_after(),
            None,
            "an owner-stopped hub never alerts"
        );
    }

    /// An acquire refused for its checkpoint shows the lease free but carries no span: the span
    /// this machine knows stays (a self-check then still finds its line told), and only an answer
    /// that shows a holder ends it.
    #[test]
    fn a_free_answer_without_the_span_keeps_the_known_span() {
        let latched = PersistedLease {
            last_role: LastRole::Standby,
            lease_capable: true,
            ..Default::default()
        };
        let (state, _) = state_at(Some("acct"), Some(latched));
        state.handle(Event::SessionOpened {
            lease_capable: true,
        });
        let mut free = free_ack("mach-b");
        free.no_holder = Some(crate::remote::protocol::SupervisorLeaseNoHolder {
            free_for_secs: Some(0),
            since: Some(1),
            fence: Some(3),
            reported_by: None,
        });
        state.note_ack(&free);
        assert_eq!(state.no_holder_span(), Some((3, 1)));

        let mut refused = free_ack("mach-b");
        refused.outcome = SupervisorLeaseOutcome::Refused;
        refused.reason_code =
            Some(crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH.into());
        state.note_ack(&refused);
        assert_eq!(state.no_holder_span(), Some((3, 1)));

        let mut held = free_ack("mach-c");
        held.outcome = SupervisorLeaseOutcome::Granted;
        state.note_ack(&held);
        assert_eq!(state.no_holder_span(), None, "a holder ends the span");
    }

    #[test]
    fn a_fence_gate_stand_down_reaches_the_hub_stop_signal() {
        use crate::agent_control::fence::{
            dispatcher_fence_gate, install_source, SupervisorFenceSource,
        };
        // Account-less, so every other stamp stays unfenced while this source is installed.
        let (state, _) = state_at(None, None);
        let (wanted, mut decisions) = watch::channel(true);
        crate::hub_runtime::install_lease_stop(Some(Arc::new(wanted)));
        let source: Arc<dyn SupervisorFenceSource> = Arc::new(state);
        install_source(Some(source));
        let gate = dispatcher_fence_gate(crate::daemon::client::DaemonClient::new(), None);

        gate.stand_down();

        assert!(decisions.has_changed().expect("stop signal alive"));
        assert!(!*decisions.borrow_and_update(), "the hub was told to stop");
        assert!(gate.stood_down());
        install_source(None);
        crate::hub_runtime::install_lease_stop(None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_fence_stand_down_releases_and_stops_renewing() {
        a_stale_fence_stand_down_case().await;
    }

    fn checkpoint(id: char, pulled: bool) -> crate::supervisor_checkpoint::StoredCheckpoint {
        crate::supervisor_checkpoint::StoredCheckpoint {
            id: id.to_string().repeat(64),
            at: 1,
            pulled,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn renews_report_a_published_checkpoint_and_a_move_release_reserves_the_target() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let cfg = config(clock, Some("acct"), None);
        let checkpoints = Arc::clone(&cfg.checkpoints);
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&relay), Arc::clone(&hub)).await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        checkpoints.publish(checkpoint('a', false));
        let published = "a".repeat(64);

        tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS + 1)).await;

        assert!(relay.sent.lock().iter().any(|(_, r)| matches!(
            r,
            SupervisorLeaseRequest::SupervisorLeaseRenew(SupervisorLeaseRenew { checkpoint_id: Some(id), .. }) if *id == published
        )));
        assert!(handle.release_to("mach-b").await, "the fake relay released");
        assert!(relay.sent.lock().iter().any(|(_, r)| matches!(
            r,
            SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                fence: 7,
                checkpoint_id: Some(id),
                reserved_for: Some(target),
                ..
            }) if *id == published && target == "mach-b"
        )));
        assert_eq!(handle.state().role(), Role::standby_unknown());
        assert!(hub.events.lock().contains(&Some(StandDownReason::Released)));
        // Auto-acquire paused after the move: no acquire goes out at the cadence.
        let acquires = relay.acquires();
        tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS * 3)).await;
        assert_eq!(relay.acquires(), acquires);
        task.abort();
    }

    /// After a move release the paused standby asks who holds the lease: the target holding
    /// it at a higher fence is named and makes this machine an auto-promotion candidate again.
    #[tokio::test(start_paused = true)]
    async fn after_a_move_the_new_holder_is_named_and_auto_acquire_resumes() {
        let relay = FakeRelay::new(Some(true));
        *relay.acquire_fence.lock() = 5;
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 5 }).await;
        assert!(handle.release_to("mach-b").await);
        // The target took the reserved lease at fence 7.
        *relay.query.lock() = Some((SupervisorLeaseOutcome::Refused, None));
        let role = wait_role(&handle, |r| {
            matches!(
                r,
                Role::Standby {
                    holder_machine_id: Some(_),
                    ..
                }
            )
        })
        .await;
        assert_eq!(
            role,
            Role::Standby {
                holder_machine_id: Some("mach-b".into()),
                holder_label: Some("Laptop B".into()),
                fence: Some(7),
            }
        );
        assert_eq!(
            handle.state().snapshot().holder_machine_id.as_deref(),
            Some("mach-b")
        );
        assert_eq!(relay.acquires(), 1, "the holder is live: no acquire");
        // The holder's lease lapses: this machine auto-acquires again.
        *relay.query.lock() = Some((SupervisorLeaseOutcome::Released, None));
        wait_role(&handle, |r| *r == Role::Holder { fence: 5 }).await;
        assert_eq!(relay.acquires(), 2);
        task.abort();
    }

    /// A free lease, or one still at the released fence (the reservation pending), keeps a
    /// released standby paused and its holder unknown.
    #[tokio::test(start_paused = true)]
    async fn after_a_move_a_free_or_reserved_lease_keeps_auto_acquire_paused() {
        for outcome in [
            SupervisorLeaseOutcome::Released,
            SupervisorLeaseOutcome::Refused,
        ] {
            let relay = FakeRelay::new(Some(true));
            let hub = Arc::new(FakeHub::default());
            let (clock, _) = test_clock();
            let (handle, task) = spawn_supervisor_lease_client(
                config(clock, Some("acct"), None),
                Arc::clone(&relay),
                Arc::clone(&hub),
            )
            .await;
            wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
            assert!(handle.release_to("mach-b").await);
            // The query answers fence 7, the released one.
            *relay.query.lock() = Some((outcome, None));
            tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS * 3)).await;
            assert!(relay.queries() >= 2, "{outcome:?}");
            assert_eq!(relay.acquires(), 1, "{outcome:?}");
            assert_eq!(
                handle.state().role(),
                Role::standby_unknown(),
                "{outcome:?}"
            );
            task.abort();
        }
    }

    fn move_releases(relay: &FakeRelay) -> usize {
        relay
            .sent
            .lock()
            .iter()
            .filter(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseRelease(_)))
            .count()
    }

    /// A move release the relay does not acknowledge as `Released` (refused with
    /// `ACCOUNT_STORE_READ_ONLY`, refused outright, or no answer) changes nothing here: the
    /// holder keeps its role and running hub, renews on, and auto-acquire stays on.
    #[tokio::test(start_paused = true)]
    async fn a_move_release_the_relay_did_not_acknowledge_keeps_the_holder() {
        for failure in [
            Ok(SupervisorLeaseOutcome::Unavailable),
            Ok(SupervisorLeaseOutcome::Refused),
            Err(LeaseCallError::Timeout),
        ] {
            let relay = FakeRelay::new(Some(true));
            let hub = Arc::new(FakeHub::default());
            let (clock, _) = test_clock();
            let (handle, task) = spawn_supervisor_lease_client(
                config(clock, Some("acct"), None),
                Arc::clone(&relay),
                Arc::clone(&hub),
            )
            .await;
            wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
            *relay.release.lock() = failure.clone();

            assert!(!handle.release_to("mach-b").await, "{failure:?}");

            assert_eq!(
                move_releases(&relay),
                1,
                "the release was sent: {failure:?}"
            );
            assert_eq!(
                handle.state().role(),
                Role::Holder { fence: 7 },
                "{failure:?}"
            );
            assert!(handle.is_holder_now());
            assert_eq!(
                *hub.events.lock(),
                vec![None],
                "the hub was never stopped: {failure:?}"
            );
            assert_eq!(handle.state().snapshot().last_role, LastRole::Holder);
            // Still renewing well past the first grant's deadline.
            let renews = relay.renews();
            tokio::time::sleep(VALID_FOR * 2).await;
            assert!(relay.renews() > renews, "renewals continue: {failure:?}");
            assert_eq!(handle.state().role(), Role::Holder { fence: 7 });
            // A plain release still stands down as before.
            assert_eq!(handle.release().await, Some(Role::standby_unknown()));
            task.abort();
        }
    }

    /// Losing the lease after a refused move: auto-acquire was never paused, so the standby
    /// asks for the lease again at its cadence.
    #[tokio::test(start_paused = true)]
    async fn a_refused_move_release_leaves_auto_acquire_on() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        *relay.release.lock() = Ok(SupervisorLeaseOutcome::Unavailable);
        assert!(!handle.release_to("mach-b").await);

        // The renew is refused: standby with no fence; the next attempt acquires again.
        *relay.renew.lock() = Ok(SupervisorLeaseOutcome::Refused);
        wait_role(&handle, |r| matches!(r, Role::Standby { .. })).await;
        let acquires = relay.acquires();
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        assert!(
            relay.acquires() > acquires,
            "auto-acquire stayed on after the refused move"
        );
        task.abort();
    }

    /// With the relay session down no release can reach the relay: none is sent, the role and
    /// the held fence stay, and the hub keeps running.
    #[tokio::test(start_paused = true)]
    async fn a_move_release_with_the_relay_session_down_changes_nothing() {
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        relay.capability.send_replace(None);
        // The session close is handled before the command (biased select).

        assert!(!handle.release_to("mach-b").await);

        assert_eq!(move_releases(&relay), 0, "no release without a session");
        assert_eq!(handle.state().role(), Role::Holder { fence: 7 });
        assert_eq!(*hub.events.lock(), vec![None]);
        // The session is back: the held fence is renewed, not re-acquired.
        let acquires = relay.acquires();
        relay.capability.send_replace(Some(true));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(relay.acquires(), acquires);
        assert!(relay.sent.lock().iter().any(|(_, r)| matches!(
            r,
            SupervisorLeaseRequest::SupervisorLeaseRenew(SupervisorLeaseRenew { fence: 7, .. })
        )));
        assert_eq!(handle.state().role(), Role::Holder { fence: 7 });
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_standby_with_the_hub_stopped_does_not_auto_promote() {
        let relay = FakeRelay::new(Some(true));
        *relay.acquire.lock() = Ok(SupervisorLeaseOutcome::Refused);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let cfg = config(clock, Some("acct"), None);
        let checkpoints = Arc::clone(&cfg.checkpoints);
        checkpoints.set_local(Some(checkpoint('b', true)));
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&relay), Arc::clone(&hub)).await;
        wait_role(&handle, |r| {
            matches!(
                r,
                Role::Standby {
                    holder_label: Some(_),
                    ..
                }
            )
        })
        .await;
        assert!(relay.sent.lock().iter().any(|(_, r)| matches!(
            r,
            SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire { checkpoint_id: Some(id), force: false, .. })
                if *id == "b".repeat(64)
        )), "a standby asks with its newest checkpoint, never forced");
        assert_eq!(
            checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("LEASE_HELD")
        );

        checkpoints.set_hub_stopped(true);
        let acquires = relay.acquires();
        let queries = relay.queries();
        tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS * 4)).await;
        assert_eq!(
            relay.acquires(),
            acquires,
            "a stopped machine does not auto-promote"
        );
        assert!(
            relay.queries() > queries,
            "a stopped standby still queries the relay to follow the holder"
        );
        // The person's own request still goes out.
        handle.acquire(false).await;
        assert_eq!(relay.acquires(), acquires + 1);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_standby_queries_the_relay_to_learn_the_holder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_file = dir.path().join(LEASE_FILE);
        write_persisted(
            &lease_file,
            &PersistedLease {
                last_role: LastRole::Standby,
                last_fence: 1,
                account_machine_count: Some(2),
                holder_machine_id: None,
                lease_capable: true,
            },
        )
        .expect("seed persisted standby lease");
        let relay = FakeRelay::new(Some(true));
        *relay.query.lock() = Some((SupervisorLeaseOutcome::Refused, None));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let cfg = config(clock, Some("acct"), Some(lease_file));
        cfg.checkpoints.set_hub_stopped(true);
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&relay), Arc::clone(&hub)).await;
        let role = wait_role(&handle, |r| {
            matches!(
                r,
                Role::Standby {
                    holder_machine_id: Some(_),
                    ..
                }
            )
        })
        .await;
        assert_eq!(
            role,
            Role::Standby {
                holder_machine_id: Some("mach-b".into()),
                holder_label: Some("Laptop B".into()),
                fence: Some(7),
            }
        );
        assert_eq!(
            relay.acquires(),
            0,
            "a stopped standby learns the holder via query, never acquire"
        );
        assert!(relay.queries() >= 1);
        assert!(hub.events.lock().is_empty(), "hub stays stopped");
        task.abort();
    }

    /// Auto-promotion asks the relay at the acquire cadence and acquires only when the
    /// checkpoint state allows it: a lease recording another checkpoint sends no acquire; the
    /// one this machine holds sends an unforced acquire carrying it.
    #[tokio::test(start_paused = true)]
    async fn a_standby_auto_acquires_only_when_its_checkpoint_matches_the_lease() {
        let relay = FakeRelay::new(Some(true));
        *relay.acquire.lock() = Ok(SupervisorLeaseOutcome::Refused);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let cfg = config(clock, Some("acct"), None);
        let checkpoints = Arc::clone(&cfg.checkpoints);
        checkpoints.set_local(Some(checkpoint('c', true)));
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&relay), Arc::clone(&hub)).await;
        wait_role(&handle, |r| {
            matches!(
                r,
                Role::Standby {
                    holder_machine_id: Some(_),
                    ..
                }
            )
        })
        .await;
        let acquires = relay.acquires();

        // The holder's lease is free but records another checkpoint: no acquire goes out.
        *relay.query.lock() = Some((SupervisorLeaseOutcome::Released, Some("d".repeat(64))));
        tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS * 3)).await;
        assert!(
            relay.queries() >= 2,
            "the standby asks the relay at its cadence"
        );
        assert_eq!(
            relay.acquires(),
            acquires,
            "a stale checkpoint never promotes"
        );
        assert!(!checkpoints.may_auto_acquire());
        assert_eq!(
            checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("CHECKPOINT_STALE")
        );
        assert!(matches!(handle.state().role(), Role::Standby { .. }));

        // It records this machine's checkpoint: the next tick acquires with it, unforced.
        *relay.query.lock() = Some((SupervisorLeaseOutcome::Released, Some("c".repeat(64))));
        *relay.acquire.lock() = Ok(SupervisorLeaseOutcome::Granted);
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;
        assert_eq!(relay.acquires(), acquires + 1);
        let sent = relay.sent.lock();
        let last_acquire = sent
            .iter()
            .rev()
            .find_map(|(_, r)| match r {
                SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => Some(acquire.clone()),
                _ => None,
            })
            .expect("an acquire was sent");
        drop(sent);
        assert_eq!(last_acquire.checkpoint_id, Some("c".repeat(64)));
        assert!(!last_acquire.force, "auto-promotion is never forced");
        task.abort();
    }

    const STORE_USER: &str = "user-1";
    /// Relay clock at the [`StoreRelay`]'s creation.
    const STORE_T0: u64 = 1_000_000;

    /// A relay answering from the production lease rules ([`lease::acquire`], [`lease::renew`],
    /// [`lease::release`]) on a temporary account store enrolling `mach-a` and `mach-b`. Its
    /// clock is the paused Tokio clock in whole seconds from [`STORE_T0`]. The query outcome,
    /// the startup quarantine and the read-only standby's answers follow
    /// `ferryx_relay::relay_server` (`query_outcome`, `quarantined_expiry`, `answer_standby_lease`).
    /// SQLite runs inline: a test fake on the paused current-thread runtime, where a blocking
    /// thread would let the runtime auto-advance the clock.
    struct StoreRelay {
        dir: tempfile::TempDir,
        start: Instant,
        quarantine_until: Mutex<u64>,
        read_only: Mutex<bool>,
        /// The lease-capable machines every answer names (`None`: a relay predating the list).
        capable: Mutex<Option<Vec<String>>>,
        /// Free query answers report the no-holder span and record its reporter
        /// ([`lease::no_holder_span`]); false: a relay that predates the record.
        spans: Mutex<bool>,
    }

    impl StoreRelay {
        fn new() -> Arc<Self> {
            let dir = tempfile::tempdir().unwrap();
            let conn =
                ferryx_account::store::store_sqlite::open_sqlite_connection(dir.path()).unwrap();
            conn.execute(
                "INSERT INTO users (user_id, email, created_at) VALUES (?1, 'o@example.com', 0)",
                [STORE_USER],
            )
            .unwrap();
            for machine in ["mach-a", "mach-b", "mach-c"] {
                conn.execute(
                    "INSERT INTO machines (machine_record_id, user_id, machine_id, display_name, public_key, \
                     attach_public_key, relay_origin, platform, enrollment_epoch, enrolled_at) \
                     VALUES (?1, ?2, ?1, ?1, 'k', 'k', 'r', 'macos', 1, 0)",
                    rusqlite::params![machine, STORE_USER],
                )
                .unwrap();
            }
            drop(conn);
            Arc::new(Self {
                dir,
                start: Instant::now(),
                quarantine_until: Mutex::new(0),
                read_only: Mutex::new(false),
                capable: Mutex::new(None),
                spans: Mutex::new(true),
            })
        }

        fn now(&self) -> u64 {
            STORE_T0 + (Instant::now() - self.start).as_secs()
        }

        /// The test-clock instant at relay time `secs`.
        fn at(&self, secs: u64) -> Instant {
            self.start + Duration::from_secs(secs - STORE_T0)
        }

        fn row(&self) -> ferryx_account::store::SupervisorLeaseRecord {
            self.row_of(lease::DEFAULT_SUPERVISOR_ID)
                .expect("a lease row")
        }

        /// Bot `bot`'s lease row, `None` before any machine leased it.
        fn row_of(&self, bot: &str) -> Option<ferryx_account::store::SupervisorLeaseRecord> {
            lease::current_in(self.dir.path(), STORE_USER, bot).unwrap()
        }

        /// Registers bot `name` in the account's registry; returns its id.
        fn create_bot(&self, name: &str) -> String {
            let now = self.now();
            lease::lease_transaction(self.dir.path(), |tx| {
                ferryx_account::supervisor_bots::create(tx, STORE_USER, name, now)
            })
            .unwrap()
            .supervisor_id
        }

        /// `machine` acquires directly at the relay (a holder this test runs no client for).
        fn seed(&self, machine: &str, checkpoint: Option<&str>) -> u64 {
            self.seed_bot(lease::DEFAULT_SUPERVISOR_ID, machine, checkpoint)
        }

        /// [`Self::seed`] for bot `bot`.
        fn seed_bot(&self, bot: &str, machine: &str, checkpoint: Option<&str>) -> u64 {
            let now = self.now();
            lease::lease_transaction(self.dir.path(), |tx| {
                lease::acquire(tx, STORE_USER, bot, machine, now, checkpoint, false)
            })
            .unwrap()
            .fence
        }

        /// A standby promotion: the epoch advances on the replica as it is (whatever it last
        /// recorded), and the relay starts writable with its startup quarantine. Returns the
        /// quarantine end.
        fn promote(&self) -> u64 {
            lease::lease_transaction(self.dir.path(), |tx| lease::bump_relay_epoch(tx)).unwrap();
            self.restart()
        }

        fn restart(&self) -> u64 {
            let end = self.now() + lease::TTL_SECS + lease::GRACE_SECS;
            *self.quarantine_until.lock() = end;
            end
        }

        /// `machine`'s clean `hub stop` at the relay: a plain release recording `checkpoint`,
        /// its final one.
        fn release(&self, machine: &str, fence: u64, checkpoint: &str) {
            self.release_bot(lease::DEFAULT_SUPERVISOR_ID, machine, fence, checkpoint);
        }

        /// [`Self::release`] for bot `bot`.
        fn release_bot(&self, bot: &str, machine: &str, fence: u64, checkpoint: &str) {
            let now = self.now();
            let released = lease::lease_transaction(self.dir.path(), |tx| {
                lease::release(tx, STORE_USER, bot, machine, fence, now, Some(checkpoint))
            })
            .unwrap();
            assert!(released);
        }

        /// The machine the relay records as having told the owner about the current free span.
        fn reporter(&self) -> Option<String> {
            self.span().reported_by
        }

        /// The current free span's key (fence, when it went free).
        fn span_since(&self) -> Option<(u64, u64)> {
            let span = self.span();
            span.fence.zip(span.since)
        }

        fn span(&self) -> crate::remote::protocol::SupervisorLeaseNoHolder {
            let now = self.now();
            lease::lease_read(self.dir.path(), |conn| {
                let row = lease::current(conn, STORE_USER, lease::DEFAULT_SUPERVISOR_ID)?;
                lease::no_holder_span(
                    conn,
                    STORE_USER,
                    lease::DEFAULT_SUPERVISOR_ID,
                    row.as_ref(),
                    now,
                    None,
                )
            })
            .unwrap()
        }

        /// The primary is down; the read-only standby answers.
        fn fail_over(&self) {
            *self.read_only.lock() = true;
        }

        /// The primary is back (same epoch) and restarts its quarantine.
        fn fail_back(&self) -> u64 {
            *self.read_only.lock() = false;
            self.restart()
        }

        fn link(self: &Arc<Self>, me: &'static str) -> Arc<StoreLink> {
            self.link_with(me, false)
        }

        /// `me`'s session; `bots`: the relay advertises `supervisorLeaseV2` too.
        fn link_with(self: &Arc<Self>, me: &'static str, bots: bool) -> Arc<StoreLink> {
            let (capability, _) = watch::channel(Some(true));
            Arc::new(StoreLink {
                relay: Arc::clone(self),
                me,
                bots: AtomicBool::new(bots),
                capability,
                sent: Mutex::new(Vec::new()),
                lose_releases: Mutex::new(false),
                lose_acquires: Mutex::new(false),
                hold_acquire: Mutex::new(None),
            })
        }

        fn answer(&self, me: &str, request: &SupervisorLeaseRequest) -> SupervisorLeaseAck {
            // The bot the frame names; a frame without `supervisorId` leases `default`.
            let bot = request.supervisor_id();
            let now = self.now();
            let dir = self.dir.path();
            let row = lease::current_in(dir, STORE_USER, bot).unwrap();
            let epoch = lease::lease_read(dir, lease::relay_epoch).unwrap();
            let read_only = *self.read_only.lock();
            let quarantined = !read_only
                && row.as_ref().is_some_and(|row| {
                    !row.released
                        && row.holder_machine_id != me
                        && now < *self.quarantine_until.lock()
                });
            let id = request.request_id();
            let describe =
                |outcome,
                 reason: Option<&str>,
                 row: Option<&ferryx_account::store::SupervisorLeaseRecord>| {
                    SupervisorLeaseAck {
                        request_id: id.to_owned(),
                        outcome,
                        fence: row.map(|row| row.fence),
                        holder_machine_id: row.map(|row| row.holder_machine_id.clone()),
                        holder_label: row.map(|row| format!("Laptop {}", row.holder_machine_id)),
                        expires_in_secs: row.map(|row| row.expires_at.saturating_sub(now)),
                        previous_expires_in_secs: None,
                        checkpoint_id: row.and_then(|row| row.checkpoint_id.clone()),
                        account_machine_count: Some(2),
                        reason_code: reason.map(str::to_owned),
                        lease_capable_machines: self.capable.lock().clone(),
                        account_lease_machines: None,
                        released: row
                            .and_then(|row| lease::release_report(row, epoch, now))
                            .map(
                                |released| crate::remote::protocol::SupervisorLeaseReleased {
                                    reserved_for_label: released
                                        .reserved_for
                                        .as_ref()
                                        .map(|target| format!("Laptop {target}")),
                                    ..released
                                },
                            ),
                        no_holder: None,
                    }
                };
            let read_only_ack = || {
                describe(
                    SupervisorLeaseOutcome::Unavailable,
                    Some("ACCOUNT_STORE_READ_ONLY"),
                    None,
                )
            };
            match request {
                SupervisorLeaseRequest::SupervisorLeaseAcquire(_)
                | SupervisorLeaseRequest::SupervisorLeaseRelease(_)
                    if read_only =>
                {
                    read_only_ack()
                }
                SupervisorLeaseRequest::SupervisorLeaseAcquire(_) if quarantined => describe(
                    SupervisorLeaseOutcome::Refused,
                    Some("LEASE_HELD"),
                    row.as_ref(),
                ),
                SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => {
                    let checkpoint = acquire.checkpoint_id.as_deref();
                    match lease::lease_transaction(dir, |tx| {
                        lease::acquire(tx, STORE_USER, bot, me, now, checkpoint, acquire.force)
                    }) {
                        Ok(granted) => {
                            describe(SupervisorLeaseOutcome::Granted, None, Some(&granted))
                        }
                        Err(error) => describe(
                            SupervisorLeaseOutcome::Refused,
                            Some(error.code()),
                            row.as_ref(),
                        ),
                    }
                }
                SupervisorLeaseRequest::SupervisorLeaseRenew(renew) if read_only => {
                    let held = row.as_ref().filter(|row| {
                        !row.released
                            && row.holder_machine_id == me
                            && row.fence == renew.fence
                            && lease::fence_epoch(renew.fence) == epoch
                    });
                    match held {
                        Some(row) if now + lease::TTL_SECS <= row.expires_at => {
                            describe(SupervisorLeaseOutcome::Renewed, None, Some(row))
                        }
                        Some(row) if now < row.expires_at => describe(
                            SupervisorLeaseOutcome::Unavailable,
                            Some("ACCOUNT_STORE_READ_ONLY"),
                            Some(row),
                        ),
                        _ => describe(
                            SupervisorLeaseOutcome::Refused,
                            Some("LEASE_NOT_HOLDER"),
                            row.as_ref(),
                        ),
                    }
                }
                SupervisorLeaseRequest::SupervisorLeaseRenew(renew) => {
                    let checkpoint = renew.checkpoint_id.as_deref();
                    match lease::lease_transaction(dir, |tx| {
                        lease::renew(tx, STORE_USER, bot, me, renew.fence, now, checkpoint)
                    }) {
                        Ok(renewed) => {
                            describe(SupervisorLeaseOutcome::Renewed, None, Some(&renewed))
                        }
                        Err(error) => describe(
                            SupervisorLeaseOutcome::Refused,
                            Some(error.code()),
                            row.as_ref(),
                        ),
                    }
                }
                SupervisorLeaseRequest::SupervisorLeaseRelease(release) => {
                    let checkpoint = release.checkpoint_id.as_deref();
                    let released =
                        lease::lease_transaction(dir, |tx| match release.reserved_for.as_deref() {
                            Some(target) => lease::release_to(
                                tx,
                                STORE_USER,
                                bot,
                                me,
                                release.fence,
                                now,
                                checkpoint,
                                target,
                            ),
                            None => lease::release(
                                tx,
                                STORE_USER,
                                bot,
                                me,
                                release.fence,
                                now,
                                checkpoint,
                            ),
                        })
                        .unwrap();
                    if !released {
                        return describe(
                            SupervisorLeaseOutcome::Refused,
                            Some("LEASE_NOT_HOLDER"),
                            row.as_ref(),
                        );
                    }
                    let row = lease::current_in(dir, STORE_USER, bot).unwrap();
                    describe(SupervisorLeaseOutcome::Released, None, row.as_ref())
                }
                SupervisorLeaseRequest::SupervisorLeaseQuery(query) => {
                    let (outcome, reason) = match &row {
                        _ if quarantined => (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD")),
                        Some(row)
                            if !row.released
                                && lease::fence_epoch(row.fence) == epoch
                                && now < row.expires_at + lease::GRACE_SECS =>
                        {
                            if row.holder_machine_id == me {
                                (SupervisorLeaseOutcome::Granted, None)
                            } else {
                                (SupervisorLeaseOutcome::Refused, Some("LEASE_HELD"))
                            }
                        }
                        _ => (SupervisorLeaseOutcome::Released, None),
                    };
                    let mut ack = describe(outcome, reason, row.as_ref());
                    if outcome == SupervisorLeaseOutcome::Released && *self.spans.lock() {
                        let report = (query.no_holder_reported && !read_only).then_some(me);
                        ack.no_holder = Some(
                            lease::lease_transaction(dir, |tx| {
                                let row = lease::current(tx, STORE_USER, bot)?;
                                lease::no_holder_span(
                                    tx,
                                    STORE_USER,
                                    bot,
                                    row.as_ref(),
                                    now,
                                    report,
                                )
                            })
                            .unwrap(),
                        );
                    }
                    ack
                }
            }
        }
    }

    /// One machine's control session to a [`StoreRelay`].
    struct StoreLink {
        relay: Arc<StoreRelay>,
        me: &'static str,
        /// The relay advertises `supervisorLeaseV2`.
        bots: AtomicBool,
        capability: watch::Sender<Option<bool>>,
        sent: Mutex<Vec<SupervisorLeaseRequest>>,
        /// Releases never reach the relay and get no answer (a lost round trip).
        lose_releases: Mutex<bool>,
        /// Acquires never reach the relay and get no answer.
        lose_acquires: Mutex<bool>,
        /// Blocks the next acquire until the test releases it, then reports `Dropped`.
        hold_acquire: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    }

    impl StoreLink {
        fn acquires(&self) -> Vec<SupervisorLeaseAcquire> {
            self.sent
                .lock()
                .iter()
                .filter_map(|r| match r {
                    SupervisorLeaseRequest::SupervisorLeaseAcquire(acquire) => {
                        Some(acquire.clone())
                    }
                    _ => None,
                })
                .collect()
        }

        fn queries(&self) -> usize {
            self.sent
                .lock()
                .iter()
                .filter(|r| matches!(r, SupervisorLeaseRequest::SupervisorLeaseQuery(_)))
                .count()
        }
    }

    #[async_trait::async_trait]
    impl LeaseTransport for StoreLink {
        fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
            self.capability.subscribe()
        }

        fn bots_capable(&self) -> bool {
            self.bots.load(Ordering::SeqCst)
        }

        async fn call(
            &self,
            request: SupervisorLeaseRequest,
        ) -> Result<SupervisorLeaseAck, LeaseCallError> {
            if self.capability.borrow().is_none() {
                return Err(LeaseCallError::NotConnected);
            }
            if matches!(request, SupervisorLeaseRequest::SupervisorLeaseAcquire(_)) {
                let hold = self.hold_acquire.lock().take();
                if let Some((started, release)) = hold {
                    self.sent.lock().push(request);
                    let _ = started.send(());
                    let _ = release.await;
                    return Err(LeaseCallError::Dropped);
                }
            }
            let lost = match request {
                SupervisorLeaseRequest::SupervisorLeaseRelease(_) => *self.lose_releases.lock(),
                SupervisorLeaseRequest::SupervisorLeaseAcquire(_) => *self.lose_acquires.lock(),
                _ => false,
            };
            if lost {
                self.sent.lock().push(request);
                return Err(LeaseCallError::Timeout);
            }
            let ack = self.relay.answer(self.me, &request);
            self.sent.lock().push(request);
            Ok(ack)
        }
    }

    fn names_holder(role: &Role, machine: &str) -> bool {
        matches!(role, Role::Standby { holder_machine_id: Some(holder), .. } if holder == machine)
    }

    fn held_fence(role: &Role) -> Option<u64> {
        match role {
            Role::Holder { fence } if *fence > 0 => Some(*fence),
            _ => None,
        }
    }

    /// Machine `machine`'s client on `relay` with `local` as its newest checkpoint.
    async fn store_client(
        relay: &Arc<StoreRelay>,
        machine: &'static str,
        local: crate::supervisor_checkpoint::StoredCheckpoint,
    ) -> (
        SupervisorLeaseHandle,
        tokio::task::JoinHandle<()>,
        Arc<StoreLink>,
        Arc<crate::supervisor_checkpoint::CheckpointState>,
    ) {
        let (clock, _) = test_clock();
        let mut cfg = config(clock, Some("acct"), None);
        cfg.machine_id = machine.into();
        cfg.checkpoints.set_local(Some(local));
        let checkpoints = Arc::clone(&cfg.checkpoints);
        let link = relay.link(machine);
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&link), Arc::new(FakeHub::default()))
                .await;
        (handle, task, link, checkpoints)
    }

    /// Machine `machine`'s client for bot `bot` on `relay`; `bots`: its relay advertises
    /// `supervisorLeaseV2`.
    async fn bot_client(
        relay: &Arc<StoreRelay>,
        machine: &'static str,
        bot: &str,
        bots: bool,
        local: crate::supervisor_checkpoint::StoredCheckpoint,
    ) -> (
        SupervisorLeaseHandle,
        tokio::task::JoinHandle<()>,
        Arc<StoreLink>,
    ) {
        let (clock, _) = test_clock();
        let mut cfg = config(clock, Some("acct"), None);
        cfg.machine_id = machine.into();
        cfg.supervisor = SupervisorId::parse(bot).unwrap();
        cfg.checkpoints.set_local(Some(local));
        let link = relay.link_with(machine, bots);
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&link), Arc::new(FakeHub::default()))
                .await;
        (handle, task, link)
    }

    /// The bot every frame a link sent named (`None`: no `supervisorId`).
    fn sent_bots(link: &StoreLink) -> Vec<Option<String>> {
        link.sent
            .lock()
            .iter()
            .map(|request| match request {
                SupervisorLeaseRequest::SupervisorLeaseAcquire(r) => r.supervisor_id.clone(),
                SupervisorLeaseRequest::SupervisorLeaseRenew(r) => r.supervisor_id.clone(),
                SupervisorLeaseRequest::SupervisorLeaseRelease(r) => r.supervisor_id.clone(),
                SupervisorLeaseRequest::SupervisorLeaseQuery(r) => r.supervisor_id.clone(),
            })
            .collect()
    }

    /// Per-bot leases: machine A hosts `work`, machine B hosts `default`. Both hold their own
    /// bot's lease at the same time and neither is Standby; every frame names its bot.
    #[tokio::test(start_paused = true)]
    async fn two_machines_hosting_different_bots_both_hold_and_neither_stands_by() {
        let relay = StoreRelay::new();
        let work = relay.create_bot("work");
        assert_eq!(work, "work");
        let (a, a_task, a_link) =
            bot_client(&relay, "mach-a", &work, true, checkpoint('a', false)).await;
        let (b, b_task, b_link) = bot_client(
            &relay,
            "mach-b",
            lease::DEFAULT_SUPERVISOR_ID,
            true,
            checkpoint('b', false),
        )
        .await;
        let a_fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        let b_fence = held_fence(&wait_role(&b, |r| held_fence(r).is_some()).await).unwrap();
        // Several renew rounds later both still hold: no bot's lease displaced the other.
        tokio::time::sleep(Duration::from_secs(3 * lease::RENEW_SECS)).await;
        assert_eq!(held_fence(&a.state().role()), Some(a_fence));
        assert_eq!(held_fence(&b.state().role()), Some(b_fence));
        assert!(!matches!(a.state().role(), Role::Standby { .. }));
        assert!(!matches!(b.state().role(), Role::Standby { .. }));
        assert_eq!(relay.row_of(&work).unwrap().holder_machine_id, "mach-a");
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        let a_bots = sent_bots(&a_link);
        assert!(!a_bots.is_empty());
        assert!(
            a_bots.iter().all(|bot| bot.as_deref() == Some("work")),
            "{a_bots:?}"
        );
        let b_bots = sent_bots(&b_link);
        assert!(!b_bots.is_empty());
        assert!(
            b_bots.iter().all(|bot| bot.as_deref() == Some("default")),
            "default is named explicitly to a v2 relay: {b_bots:?}"
        );
        assert_eq!(a.state().supervisor().as_str(), "work");
        a_task.abort();
        b_task.abort();
    }

    /// A second machine hosting `work` stands by behind `work`'s holder, never behind
    /// `default`'s, and takes `work` over once its holder released it.
    #[tokio::test(start_paused = true)]
    async fn a_second_host_of_a_bot_stands_by_and_takes_over_after_the_release() {
        let relay = StoreRelay::new();
        let work = relay.create_bot("work");
        let shared = checkpoint('w', true);
        // `default` is held elsewhere the whole time.
        relay.seed("mach-b", None);
        let fence = relay.seed_bot(&work, "mach-a", Some(shared.id.as_str()));
        let (c, c_task, c_link) = bot_client(&relay, "mach-c", &work, true, shared.clone()).await;
        // Standby behind `work`'s holder, not `default`'s (mach-b).
        let standby = wait_role(&c, |r| names_holder(r, "mach-a")).await;
        assert!(matches!(standby, Role::Standby { .. }), "{standby:?}");
        assert!(!c.state().is_holder_now());

        relay.release_bot(&work, "mach-a", fence, &shared.id);
        let taken = held_fence(&wait_role(&c, |r| held_fence(r).is_some()).await).unwrap();
        assert!(taken > fence);
        let row = relay.row_of(&work).unwrap();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.released),
            ("mach-c", false)
        );
        assert_eq!(
            relay.row().holder_machine_id,
            "mach-b",
            "default never moved"
        );
        assert!(sent_bots(&c_link)
            .iter()
            .all(|bot| bot.as_deref() == Some("work")));
        c_task.abort();
    }

    /// Against a relay without `supervisorLeaseV2` a machine hosting `work` is
    /// `SUPERVISOR_RELAY_TOO_OLD`: its hub never starts and it sends nothing (a frame there
    /// would lease `default`). A machine hosting `default` on the same relay keeps leasing it
    /// with v1 frames.
    #[tokio::test(start_paused = true)]
    async fn hosting_a_bot_on_a_v1_relay_is_too_old_while_default_keeps_working() {
        let relay = StoreRelay::new();
        let work = relay.create_bot("work");
        let (a, a_task, a_link) =
            bot_client(&relay, "mach-a", &work, false, checkpoint('a', false)).await;
        let (b, b_task, b_link) = bot_client(
            &relay,
            "mach-b",
            lease::DEFAULT_SUPERVISOR_ID,
            false,
            checkpoint('b', false),
        )
        .await;
        held_fence(&wait_role(&b, |r| held_fence(r).is_some()).await).unwrap();
        let too_old = wait_role(&a, |r| matches!(r, Role::Unleased { .. })).await;
        assert_eq!(
            too_old,
            Role::Unleased {
                reason: crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD.into()
            }
        );
        tokio::time::sleep(Duration::from_secs(3 * lease::RENEW_SECS)).await;
        assert!(a_link.sent.lock().is_empty(), "nothing is sent for work");
        assert!(!a.state().may_act_now());
        assert_eq!(
            a.state().unavailable().map(|(code, _)| code),
            Some(crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD)
        );
        assert!(relay.row_of(&work).is_none(), "work was never leased");
        assert!(held_fence(&b.state().role()).is_some());
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        let b_bots = sent_bots(&b_link);
        assert!(!b_bots.is_empty());
        assert!(b_bots.iter().all(Option::is_none), "v1 frames: {b_bots:?}");
        // An explicit query for `work` is refused locally too.
        assert!(a.query().await.is_none());
        assert!(a_link.sent.lock().is_empty());
        a_task.abort();
        b_task.abort();
    }

    /// A non-default bot whose relay session drops while its claim is in flight stays stopped
    /// until the relay reconnects, then claims its own row with `supervisorId` and leaves
    /// `default` untouched.
    #[tokio::test(start_paused = true)]
    async fn non_default_bot_reconnects_after_relay_drop_during_claim() {
        let relay = StoreRelay::new();
        let work = relay.create_bot("work");
        relay.seed("mach-b", None);

        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let link = relay.link_with("mach-a", true);
        *link.hold_acquire.lock() = Some((started_tx, release_rx));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let mut cfg = config(clock, Some("acct"), None);
        cfg.machine_id = "mach-a".into();
        cfg.supervisor = SupervisorId::parse(&work).unwrap();
        cfg.checkpoints.set_local(Some(checkpoint('a', false)));
        let (a, a_task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&link), Arc::clone(&hub)).await;

        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("claim entered flight")
            .expect("sender alive");
        assert!(!a.state().is_holder_now());
        assert!(hub.events.lock().is_empty());
        assert!(relay.row_of(&work).is_none());

        link.capability.send_replace(None);
        release_tx.send(()).unwrap();
        // `select!` is biased toward `capability.changed()`, so this query completes only
        // after `SessionClosed` was processed.
        assert!(a.query().await.is_none());
        assert!(!a.state().is_holder_now());
        assert!(hub.events.lock().is_empty());
        assert!(relay.row_of(&work).is_none());

        link.capability.send_replace(Some(true));
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert!(a.query().await.is_some());
        assert!(fence > 0);
        assert!(a.state().is_holder_now());
        assert!(hub.events.lock().contains(&None), "hub started after claim");
        assert_eq!(relay.row_of(&work).unwrap().holder_machine_id, "mach-a");
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        let sent = sent_bots(&link);
        assert!(!sent.is_empty());
        assert!(
            sent.iter().all(|bot| bot.as_deref() == Some("work")),
            "{sent:?}"
        );
        a_task.abort();
    }

    /// A non-default bot holding a lease on a v2 relay stands down as
    /// `SUPERVISOR_RELAY_TOO_OLD` when the relay reconnects without `supervisorLeaseV2`,
    /// stopping its hub and sending no frame that could touch `default`.
    #[tokio::test(start_paused = true)]
    async fn non_default_bot_stands_down_on_v2_to_v1_downgrade_while_holding() {
        let relay = StoreRelay::new();
        let work = relay.create_bot("work");
        relay.seed("mach-b", None);

        let link = relay.link_with("mach-a", true);
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let mut cfg = config(clock, Some("acct"), None);
        cfg.machine_id = "mach-a".into();
        cfg.supervisor = SupervisorId::parse(&work).unwrap();
        cfg.checkpoints.set_local(Some(checkpoint('a', false)));
        let (a, a_task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&link), Arc::clone(&hub)).await;

        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert!(a.query().await.is_some());
        assert!(fence > 0);
        assert_eq!(relay.row_of(&work).unwrap().holder_machine_id, "mach-a");
        assert!(hub.events.lock().contains(&None));
        let sent_before = link.sent.lock().len();

        // Drop and reconnect to a relay that does not advertise `supervisorLeaseV2`.
        link.bots.store(false, Ordering::SeqCst);
        link.capability.send_replace(None);
        // `biased;` processes `SessionClosed` first, and `call()` refuses non-default locally.
        assert!(a.query().await.is_none());
        link.capability.send_replace(Some(true));

        let downgraded = wait_role(&a, |r| matches!(r, Role::Unleased { .. })).await;
        assert!(a.query().await.is_none());
        assert_eq!(
            downgraded,
            Role::Unleased {
                reason: crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD.into()
            }
        );
        assert!(!a.state().is_holder_now());
        assert!(!a.state().may_act_now());
        assert_eq!(
            a.state().unavailable().map(|(code, _)| code),
            Some(crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD)
        );
        assert!(
            hub.events
                .lock()
                .contains(&Some(StandDownReason::RelayLeaseUnsupported)),
            "hub stopped on downgrade: {:?}",
            *hub.events.lock()
        );
        assert_eq!(
            link.sent.lock().len(),
            sent_before,
            "no frame sent after v2->v1 downgrade"
        );
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        a_task.abort();
    }

    /// A legacy `supervisor-lease.json` (a holder of `default` at fence 9) is never read for
    /// another bot: `work` has its own file and boots standby, renewing nothing.
    #[test]
    fn another_bot_never_reads_the_default_lease_file() {
        let work = SupervisorId::parse("work").unwrap();
        assert_eq!(lease_file_name(&SupervisorId::default()), LEASE_FILE);
        assert_eq!(lease_file_name(&work), "supervisor-lease-work.json");
        let dir = tempfile::tempdir().unwrap();
        write_persisted(
            &dir.path().join(LEASE_FILE),
            &PersistedLease {
                last_role: LastRole::Holder,
                last_fence: 9,
                account_machine_count: Some(1),
                holder_machine_id: Some("mach-a".into()),
                lease_capable: true,
            },
        )
        .unwrap();
        assert_eq!(
            read_persisted(&dir.path().join(lease_file_name(&work))),
            None
        );
    }

    /// Lagging-replica promotion: A holds with checkpoint `o` recorded and has since reported
    /// `n` to the old primary; the promoted replica predates that report. A's renew of its
    /// old-epoch fence is refused (`LEASE_NOT_HOLDER`) and A is standby naming itself; its
    /// query finds its own row free with the lagging `o`. A auto-acquires (unforced, epoch 1)
    /// inside the quarantine, so B, a standby holding exactly `o`, is never granted.
    #[tokio::test(start_paused = true)]
    async fn after_a_lagging_replica_promotion_the_old_holder_reacquires_and_the_lagging_standby_does_not(
    ) {
        let relay = StoreRelay::new();
        let old = checkpoint('o', true);
        let newer = checkpoint('n', false);
        let (a, a_task, a_link, a_checkpoints) = store_client(&relay, "mach-a", old.clone()).await;
        wait_role(&a, |r| held_fence(r).is_some()).await;
        assert_eq!(relay.row().checkpoint_id.as_deref(), Some(old.id.as_str()));
        // `n` reached the old primary; the replica restored for the promotion lacks it.
        a_checkpoints.publish(newer.clone());
        a_checkpoints.mark_reported(&newer.id);
        let (b, b_task, b_link, b_checkpoints) = store_client(&relay, "mach-b", old.clone()).await;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;
        assert_eq!(
            b_link.acquires().len(),
            1,
            "B's first acquire, refused while A holds"
        );

        let quarantine_end = relay.promote();
        wait_role(&a, |r| names_holder(r, "mach-a")).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert!(
            relay.now() < quarantine_end,
            "A re-acquired inside the quarantine"
        );
        assert_eq!(lease::fence_epoch(fence), 1);
        let last = a_link.acquires().pop().expect("A acquired");
        assert_eq!(
            (last.checkpoint_id.as_deref(), last.force),
            (Some(newer.id.as_str()), false)
        );
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence),
            ("mach-a", fence)
        );
        assert_eq!(row.checkpoint_id.as_deref(), Some(newer.id.as_str()));

        // Well past the quarantine: A renews on, B only ever saw the lease held.
        tokio::time::sleep_until(
            relay.at(quarantine_end) + Duration::from_secs(lease::RENEW_SECS * 3),
        )
        .await;
        assert_eq!(a.state().role(), Role::Holder { fence });
        assert_eq!(relay.row().holder_machine_id, "mach-a");
        assert_eq!(
            b_link.acquires().len(),
            1,
            "B never asked for the lease again"
        );
        assert!(
            b_link.queries() >= 2,
            "B kept asking the relay at its cadence"
        );
        assert!(names_holder(&b.state().role(), "mach-a"));
        assert_eq!(
            b_checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("LEASE_HELD")
        );
        a_task.abort();
        b_task.abort();
    }

    /// Same epoch, past grace: A published `n` while the primary was down; the read-only
    /// standby never records a renew's checkpoint and never extends the lease, so A stands
    /// down and is told it no longer holds. After failback the row is free past grace, names
    /// A and records the older `o`: A auto-acquires its own row (same fence) recording `n`.
    #[tokio::test(start_paused = true)]
    async fn a_holder_lapsed_past_grace_with_an_unreported_checkpoint_reacquires_its_own_row() {
        let relay = StoreRelay::new();
        let old = checkpoint('o', true);
        let newer = checkpoint('n', false);
        let (a, a_task, a_link, a_checkpoints) = store_client(&relay, "mach-a", old.clone()).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        relay.fail_over();
        a_checkpoints.publish(newer.clone());
        let expires_at = relay.row().expires_at;

        wait_role(&a, |r| names_holder(r, "mach-a")).await;
        tokio::time::sleep_until(relay.at(expires_at + lease::GRACE_SECS)).await;
        assert_eq!(
            relay.row().checkpoint_id.as_deref(),
            Some(old.id.as_str()),
            "the standby recorded nothing"
        );
        assert_eq!(
            a_checkpoints.unreported().as_deref(),
            Some(newer.id.as_str())
        );
        relay.fail_back();

        wait_role(&a, |r| *r == Role::Holder { fence }).await;
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence),
            ("mach-a", fence),
            "same epoch: the same fence"
        );
        assert!(
            relay.now() >= expires_at + lease::GRACE_SECS,
            "taken past grace"
        );
        assert_eq!(row.checkpoint_id.as_deref(), Some(newer.id.as_str()));
        let last = a_link.acquires().pop().expect("A acquired");
        assert!(!last.force, "auto-promotion is never forced");
        a_task.abort();
    }

    /// The own-row exemption is only for the row's holder: B, whose newest checkpoint is not
    /// the one A's free row records, never auto-acquires; with the recorded one it does.
    #[tokio::test(start_paused = true)]
    async fn another_machine_with_a_mismatched_checkpoint_still_never_auto_acquires() {
        let relay = StoreRelay::new();
        let old = checkpoint('o', true);
        let fence = relay.seed("mach-a", Some(old.id.as_str()));
        let (b, b_task, b_link, b_checkpoints) =
            store_client(&relay, "mach-b", checkpoint('x', true)).await;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;
        let expires_at = relay.row().expires_at;

        tokio::time::sleep_until(
            relay.at(expires_at + lease::GRACE_SECS) + Duration::from_secs(lease::RENEW_SECS * 3),
        )
        .await;
        assert_eq!(
            b_link.acquires().len(),
            1,
            "only B's first acquire, refused while A held"
        );
        assert!(b_link.queries() >= 2);
        assert!(!b_checkpoints.may_auto_acquire());
        assert_eq!(
            b_checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("CHECKPOINT_STALE")
        );
        assert_eq!(
            (relay.row().holder_machine_id.as_str(), relay.row().fence),
            ("mach-a", fence)
        );

        b_checkpoints.set_local(Some(old.clone()));
        let taken = held_fence(&wait_role(&b, |r| held_fence(r).is_some()).await).unwrap();
        assert!(taken > fence);
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        b_task.abort();
    }

    /// A [`RecordedCheckpointSync`] that can serve `serves` only (the released holder's final
    /// checkpoint) after `delay`, and records what it was asked for, from which holder, and
    /// when each pull began and ended.
    struct FakeSync {
        serves: crate::supervisor_checkpoint::StoredCheckpoint,
        delay: Duration,
        asked: Mutex<Vec<(String, Option<String>)>>,
        pulls: watch::Sender<Vec<(Instant, Instant)>>,
    }

    impl FakeSync {
        fn new(
            serves: crate::supervisor_checkpoint::StoredCheckpoint,
            delay: Duration,
        ) -> Arc<Self> {
            Arc::new(Self {
                serves,
                delay,
                asked: Mutex::new(Vec::new()),
                pulls: watch::channel(Vec::new()).0,
            })
        }
    }

    #[async_trait::async_trait]
    impl RecordedCheckpointSync for FakeSync {
        async fn sync(
            &self,
            recorded: &str,
            holder: Option<String>,
            _peers: Vec<String>,
            me: &str,
        ) -> Option<crate::supervisor_checkpoint::StoredCheckpoint> {
            assert_ne!(holder.as_deref(), Some(me), "never pulled from itself");
            self.asked.lock().push((recorded.to_owned(), holder));
            let began = Instant::now();
            tokio::time::sleep(self.delay).await;
            self.pulls
                .send_modify(|pulls| pulls.push((began, Instant::now())));
            (self.serves.id == recorded).then(|| self.serves.clone())
        }
    }

    /// `machine` as an account standby whose relay already latched the lease (every account
    /// machine after its first lease session), `local` its newest checkpoint, `sync` its pull of
    /// a free lease's recorded checkpoint and `hub_stopped` the owner's stop on it.
    async fn store_standby(
        relay: &Arc<StoreRelay>,
        machine: &'static str,
        local: crate::supervisor_checkpoint::StoredCheckpoint,
        sync: Arc<FakeSync>,
        hub_stopped: bool,
    ) -> (
        SupervisorLeaseHandle,
        tokio::task::JoinHandle<()>,
        Arc<StoreLink>,
        Arc<crate::supervisor_checkpoint::CheckpointState>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lease_file = dir.path().join(LEASE_FILE);
        write_persisted(
            &lease_file,
            &PersistedLease {
                last_role: LastRole::Standby,
                last_fence: 1,
                account_machine_count: Some(3),
                holder_machine_id: None,
                lease_capable: true,
            },
        )
        .unwrap();
        let (clock, _) = test_clock();
        let mut cfg = config(clock, Some("acct"), Some(lease_file));
        cfg.machine_id = machine.into();
        cfg.checkpoints.set_local(Some(local));
        cfg.checkpoints.set_hub_stopped(hub_stopped);
        cfg.recorded_sync = Some(sync);
        let checkpoints = Arc::clone(&cfg.checkpoints);
        let link = relay.link(machine);
        let (handle, task) =
            spawn_supervisor_lease_client(cfg, Arc::clone(&link), Arc::new(FakeHub::default()))
                .await;
        (handle, task, link, checkpoints, dir)
    }

    /// The 2026-12-18 outage: the holder's clean stop released the lease recording its final
    /// checkpoint, which no standby had (they pull the holder's newest only every few minutes),
    /// so every standby was refused by the checkpoint rule and none took the lease. A standby
    /// now pulls exactly the recorded checkpoint from the released holder and takes the lease
    /// through the relay's own rule: unforced, at a higher fence, presenting that checkpoint,
    /// and the final checkpoint is imported as a hand-off (it was taken after the hub stopped).
    #[tokio::test(start_paused = true)]
    async fn a_released_lease_is_taken_by_a_standby_that_pulls_the_recorded_checkpoint() {
        let relay = StoreRelay::new();
        let older = checkpoint('o', true);
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(older.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let sync = FakeSync::new(last.clone(), Duration::ZERO);
        let (a, a_task, a_link, a_checkpoints, _dir) =
            store_standby(&relay, "mach-a", older, Arc::clone(&sync), false).await;

        let taken = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();

        assert!(taken > fence, "a new fence fences the released holder out");
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.released),
            ("mach-a", false)
        );
        assert_eq!(row.checkpoint_id.as_deref(), Some(last.id.as_str()));
        let acquired = a_link.acquires().pop().expect("A acquired");
        assert_eq!(
            (acquired.checkpoint_id.as_deref(), acquired.force),
            (Some(last.id.as_str()), false),
            "the recorded checkpoint, never forced"
        );
        assert_eq!(
            *sync.asked.lock(),
            vec![(last.id.clone(), Some("mach-b".to_owned()))],
            "pulled once, from the released holder"
        );
        assert_eq!(
            a_checkpoints.pending_import(),
            Some((
                last.id.clone(),
                crate::supervisor_checkpoint::ImportKind::Handoff
            ))
        );
        assert_eq!(a.state().no_holder_for(), None);
        assert!(!a.state().no_holder_alert());
        a_task.abort();
    }

    /// A machine whose owner stopped the hub never takes the lease, not even a released one
    /// recording exactly its own checkpoint, pulls nothing for it, and never raises the
    /// no-holder alert however long the lease stays free: the owner stopped it, so it is not the
    /// machine that reports the gap.
    #[tokio::test(start_paused = true)]
    async fn an_owner_stopped_standby_never_promotes_and_never_alerts() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let sync = FakeSync::new(last.clone(), Duration::ZERO);
        let (a, a_task, a_link, a_checkpoints, _dir) =
            store_standby(&relay, "mach-a", last.clone(), Arc::clone(&sync), true).await;
        let alerts = a.state().subscribe_no_holder_alert();

        tokio::time::sleep(NO_HOLDER_ALERT_AFTER * 10).await;

        assert!(
            a.state()
                .no_holder_for()
                .is_some_and(|none| none > NO_HOLDER_ALERT_AFTER),
            "the relay shows the lease free all along"
        );
        assert!(!a.state().no_holder_alert());
        assert!(
            !alerts.has_changed().expect("lease client alive"),
            "the alert was never raised"
        );
        assert!(
            a_link.acquires().is_empty(),
            "an owner-stopped hub never promotes"
        );
        assert!(a_link.queries() >= 2, "it still follows the lease");
        assert!(
            sync.asked.lock().is_empty(),
            "nothing pulled for a promotion"
        );
        assert_eq!(
            a_checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("HUB_STOPPED")
        );
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.released),
            ("mach-b", true)
        );
        a_task.abort();
    }

    /// An eligible standby that cannot take a free lease (no machine serves the checkpoint it
    /// records) raises the no-holder alert once the relay has shown the lease free past
    /// [`NO_HOLDER_ALERT_AFTER`] (watched by the owner self-check, read by `hub status`), and
    /// clears it once a machine holds the lease again.
    #[tokio::test(start_paused = true)]
    async fn an_eligible_standby_that_cannot_promote_alerts_until_a_machine_holds_the_lease() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let started = Instant::now();
        let sync = FakeSync::new(checkpoint('x', true), Duration::ZERO);
        let (a, a_task, a_link, _, _dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            Arc::clone(&sync),
            false,
        )
        .await;
        let mut alerts = a.state().subscribe_no_holder_alert();

        tokio::time::timeout(Duration::from_secs(600), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");

        assert!(
            Instant::now() >= started + NO_HOLDER_ALERT_AFTER,
            "not before the threshold"
        );
        assert!(held_fence(&a.state().role()).is_none());
        assert!(
            !sync.asked.lock().is_empty(),
            "it tried to pull the recorded checkpoint"
        );
        assert!(a_link.acquires().iter().all(|acquire| !acquire.force));

        // Another machine takes the lease: the alert clears on the next relay answer.
        relay.seed("mach-c", Some(last.id.as_str()));
        tokio::time::timeout(Duration::from_secs(600), alerts.wait_for(|alert| !*alert))
            .await
            .expect("alert cleared in bounded (paused) time")
            .expect("lease client alive");
        assert_eq!(a.state().no_holder_for(), None);
        assert!(names_holder(&a.state().role(), "mach-c"));
        a_task.abort();
    }

    /// Several eligible standbys see the same free lease: exactly one reports it first (lowest
    /// machine id, with the row's last holder ranked last), and the next one only after
    /// [`NO_HOLDER_REPORTER_FALLBACK`] more, so the owner hears it once and still hears it when
    /// the first reporter is offline.
    #[tokio::test(start_paused = true)]
    async fn one_standby_reports_no_holder_first_and_the_next_only_after_the_fallback() {
        let relay = StoreRelay::new();
        *relay.capable.lock() = Some(vec!["mach-a".into(), "mach-b".into(), "mach-c".into()]);
        let last = checkpoint('f', true);
        // mach-a, the lowest id, is the released holder: it reports last.
        let fence = relay.seed("mach-a", Some(last.id.as_str()));
        relay.release("mach-a", fence, &last.id);
        let started = Instant::now();
        let relay_ref = &relay;
        let standby = move |machine| {
            store_standby(
                relay_ref,
                machine,
                checkpoint('o', true),
                FakeSync::new(checkpoint('x', true), Duration::ZERO),
                false,
            )
        };
        let (b, b_task, _, _, _b_dir) = standby("mach-b").await;
        let (c, c_task, _, _, _c_dir) = standby("mach-c").await;
        let mut b_alerts = b.state().subscribe_no_holder_alert();
        let mut c_alerts = c.state().subscribe_no_holder_alert();

        tokio::time::timeout(Duration::from_secs(600), b_alerts.wait_for(|alert| *alert))
            .await
            .expect("mach-b reports in bounded (paused) time")
            .expect("lease client alive");
        assert!(Instant::now() >= started + NO_HOLDER_ALERT_AFTER);
        assert!(!c.state().no_holder_alert(), "mach-c waits for mach-b");

        // mach-b goes offline; mach-c reports in its place, but only after the fallback.
        b_task.abort();
        tokio::time::timeout(
            NO_HOLDER_REPORTER_FALLBACK * 2,
            c_alerts.wait_for(|alert| *alert),
        )
        .await
        .expect("mach-c reports in bounded (paused) time")
        .expect("lease client alive");
        assert!(Instant::now() >= started + NO_HOLDER_ALERT_AFTER + NO_HOLDER_REPORTER_FALLBACK);
        c_task.abort();
    }

    /// The relay session drops while the lease is free: the span ends instead of running on the
    /// relay's last word, no alert is raised however long the session stays down, and status
    /// reports the lease unavailable. Back online on a relay that predates the span record, the
    /// span starts afresh.
    #[tokio::test(start_paused = true)]
    async fn a_closed_relay_session_never_counts_as_an_account_without_a_holder() {
        let relay = StoreRelay::new();
        *relay.spans.lock() = false;
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let sync = FakeSync::new(checkpoint('x', true), Duration::ZERO);
        let (a, a_task, a_link, _, _dir) =
            store_standby(&relay, "mach-a", checkpoint('o', true), sync, false).await;
        wait_role(&a, |r| names_holder(r, "mach-b")).await;
        assert!(
            a.state().no_holder_for().is_some(),
            "the relay shows it free"
        );
        assert_eq!(a.state().unavailable(), None);
        let mut alerts = a.state().subscribe_no_holder_alert();

        a_link.capability.send_replace(None);
        tokio::time::sleep(NO_HOLDER_ALERT_AFTER * 5).await;

        assert_eq!(a.state().no_holder_for(), None);
        assert!(!a.state().no_holder_alert());
        assert!(
            !alerts.has_changed().expect("lease client alive"),
            "never alerted while the relay was unreachable"
        );
        assert_eq!(
            a.state().unavailable().map(|(code, _)| code),
            Some(LEASE_RELAY_SESSION_DOWN)
        );

        let reopened = Instant::now();
        a_link.capability.send_replace(Some(true));
        tokio::time::timeout(Duration::from_secs(600), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");
        assert!(
            Instant::now() >= reopened + NO_HOLDER_ALERT_AFTER,
            "counted from the reconnect"
        );
        assert_eq!(a.state().unavailable(), None);
        a_task.abort();
    }

    /// Back online after a session flap, a relay that records spans gives the span's age, so a
    /// span that ran past the threshold before the flap alerts at once instead of starting
    /// over; the view stays unsettled (the self-check records nothing) until that answer.
    #[tokio::test(start_paused = true)]
    async fn a_relay_session_flap_resumes_the_no_holder_span() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let sync = FakeSync::new(checkpoint('x', true), Duration::ZERO);
        let (a, a_task, a_link, _, _dir) =
            store_standby(&relay, "mach-a", checkpoint('o', true), sync, false).await;
        let mut alerts = a.state().subscribe_no_holder_alert();
        tokio::time::timeout(Duration::from_secs(600), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");
        assert!(a.state().view_settled());

        a_link.capability.send_replace(None);
        let mut settled = a.state().subscribe_view_settled();
        tokio::time::timeout(Duration::from_secs(60), alerts.wait_for(|alert| !*alert))
            .await
            .expect("alert cleared while the session is down")
            .expect("lease client alive");
        assert!(a.state().view_settled(), "relay down is a settled view");

        let reopened = Instant::now();
        a_link.capability.send_replace(Some(true));
        tokio::time::timeout(Duration::from_secs(60), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised again in bounded (paused) time")
            .expect("lease client alive");
        assert!(
            Instant::now() < reopened + NO_HOLDER_ALERT_AFTER,
            "the span resumed from the relay's record"
        );
        assert!(*settled.borrow_and_update());
        a_task.abort();
    }

    /// The first reporter delivered its line and told the relay: a later machine in the order
    /// never raises the alert for that span, however long it lasts, even with the first
    /// reporter still alive.
    #[tokio::test(start_paused = true)]
    async fn a_span_reported_by_one_machine_is_never_raised_by_another() {
        let relay = StoreRelay::new();
        *relay.capable.lock() = Some(vec!["mach-a".into(), "mach-b".into(), "mach-c".into()]);
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-a", Some(last.id.as_str()));
        relay.release("mach-a", fence, &last.id);
        let standby = |machine| {
            store_standby(
                &relay,
                machine,
                checkpoint('o', true),
                FakeSync::new(checkpoint('x', true), Duration::ZERO),
                false,
            )
        };
        let (b, b_task, _, _, _b_dir) = standby("mach-b").await;
        let (c, c_task, _, _, _c_dir) = standby("mach-c").await;
        let mut b_alerts = b.state().subscribe_no_holder_alert();
        let c_alerts = c.state().subscribe_no_holder_alert();
        tokio::time::timeout(Duration::from_secs(600), b_alerts.wait_for(|alert| *alert))
            .await
            .expect("mach-b reports in bounded (paused) time")
            .expect("lease client alive");
        assert!(
            !c.state().view_settled(),
            "mach-c's alert is still undecided: its self-check records nothing"
        );

        b.state().note_no_holder_delivered(relay.span_since());
        tokio::time::sleep(NO_HOLDER_REPORTER_FALLBACK * 3).await;

        assert_eq!(relay.reporter().as_deref(), Some("mach-b"));
        assert!(b.state().no_holder_alert());
        assert!(!c.state().no_holder_alert());
        assert!(
            !c_alerts.has_changed().expect("lease client alive"),
            "mach-c never alerted"
        );
        assert!(
            c.state().view_settled(),
            "mach-c knows it never reports this span"
        );
        b_task.abort();
        c_task.abort();
    }

    /// On a relay that predates the span record, only the first machine in the order reports:
    /// a later one never does while the earlier one still speaks to the relay.
    #[tokio::test(start_paused = true)]
    async fn without_the_relays_record_only_the_first_reporter_alerts() {
        let relay = StoreRelay::new();
        *relay.spans.lock() = false;
        *relay.capable.lock() = Some(vec!["mach-a".into(), "mach-b".into(), "mach-c".into()]);
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-a", Some(last.id.as_str()));
        relay.release("mach-a", fence, &last.id);
        let standby = |machine| {
            store_standby(
                &relay,
                machine,
                checkpoint('o', true),
                FakeSync::new(checkpoint('x', true), Duration::ZERO),
                false,
            )
        };
        let (b, b_task, _, _, _b_dir) = standby("mach-b").await;
        let (c, c_task, _, _, _c_dir) = standby("mach-c").await;
        let c_alerts = c.state().subscribe_no_holder_alert();

        tokio::time::sleep(NO_HOLDER_ALERT_AFTER + NO_HOLDER_REPORTER_FALLBACK * 3).await;

        assert!(b.state().no_holder_alert());
        assert!(!c.state().no_holder_alert());
        assert!(!c_alerts.has_changed().expect("lease client alive"));
        b_task.abort();
        c_task.abort();
    }

    /// The reporter restarts mid-span: its fresh client knows nothing until the relay answers
    /// (the view is unsettled, so the hub's self-check cannot reset the told line), then the
    /// relay's record raises its alert at once, without a new threshold wait.
    #[tokio::test(start_paused = true)]
    async fn a_restarted_reporter_resumes_its_alert_from_the_relays_record() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let (a, a_task, _, _, _dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            FakeSync::new(checkpoint('x', true), Duration::ZERO),
            false,
        )
        .await;
        let mut alerts = a.state().subscribe_no_holder_alert();
        tokio::time::timeout(Duration::from_secs(600), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");
        a.state().note_no_holder_delivered(relay.span_since());
        tokio::time::sleep(IDLE_CHECK * 2).await;
        assert_eq!(relay.reporter().as_deref(), Some("mach-a"));
        a_task.abort();

        let restarted = Instant::now();
        let (again, again_task, _, _, _again_dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            FakeSync::new(checkpoint('x', true), Duration::ZERO),
            false,
        )
        .await;
        let mut settled = again.state().subscribe_view_settled();
        let mut again_alerts = again.state().subscribe_no_holder_alert();
        tokio::time::timeout(
            Duration::from_secs(60),
            again_alerts.wait_for(|alert| *alert),
        )
        .await
        .expect("alert resumed in bounded (paused) time")
        .expect("lease client alive");
        assert!(Instant::now() < restarted + NO_HOLDER_ALERT_AFTER);
        assert!(*settled.borrow_and_update());
        again_task.abort();
    }

    /// Restarted after its line went out but before the relay recorded it: the recovered line
    /// is reported at once, the relay records this machine, and its alert is raised again
    /// without the threshold wait, so a later machine in the order stays silent.
    #[tokio::test(start_paused = true)]
    async fn a_line_delivered_before_a_restart_is_reported_to_the_relay() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let started = Instant::now();
        let (a, a_task, _, _, _dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            FakeSync::new(checkpoint('x', true), Duration::ZERO),
            false,
        )
        .await;
        a.state().note_no_holder_delivered(relay.span_since());
        let mut alerts = a.state().subscribe_no_holder_alert();
        tokio::time::timeout(Duration::from_secs(60), alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");
        assert!(Instant::now() < started + NO_HOLDER_ALERT_AFTER);
        assert_eq!(relay.reporter().as_deref(), Some("mach-a"));
        a_task.abort();
    }

    /// A line delivered about an earlier span (sent before a restart, while another machine
    /// then held the lease and lost it) is never reported for the span after it, even when both
    /// went free in the same relay second (the fence tells them apart): the relay records no
    /// reporter and this machine waits out the full threshold instead of alerting at once.
    #[tokio::test(start_paused = true)]
    async fn a_line_about_an_earlier_span_is_not_reported_for_a_later_one() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let earlier = relay.span_since().expect("a free span");
        // Another machine's grant is a new fence, in the same relay second.
        let fence = relay.seed("mach-c", Some(last.id.as_str()));
        relay.release("mach-c", fence, &last.id);
        let later = relay.span_since().expect("a free span");
        assert_eq!(later.1, earlier.1, "the same relay second");
        assert_ne!(later, earlier);
        let started = Instant::now();
        let (a, a_task, _, _, _dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            FakeSync::new(checkpoint('x', true), Duration::ZERO),
            false,
        )
        .await;
        a.state().note_no_holder_delivered(Some(earlier));
        let mut alerts = a.state().subscribe_no_holder_alert();
        tokio::time::timeout(NO_HOLDER_ALERT_AFTER * 2, alerts.wait_for(|alert| *alert))
            .await
            .expect("alert raised in bounded (paused) time")
            .expect("lease client alive");
        assert!(
            Instant::now() >= started + NO_HOLDER_ALERT_AFTER,
            "no instant alert from a record of another span"
        );
        assert!(!a.state().no_holder_delivered());
        assert_eq!(relay.reporter(), None);
        a_task.abort();
    }

    /// A failed pull of the recorded checkpoint is not asked for again until
    /// [`RECORDED_SYNC_RETRY`] after it gave up, even when the pull itself ran longer than that.
    #[tokio::test(start_paused = true)]
    async fn a_failed_slow_pull_waits_the_retry_window_from_its_end() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', true);
        let fence = relay.seed("mach-b", Some(last.id.as_str()));
        relay.release("mach-b", fence, &last.id);
        let sync = FakeSync::new(
            checkpoint('x', true),
            RECORDED_SYNC_RETRY + Duration::from_secs(30),
        );
        let (_a, a_task, _, _, _dir) = store_standby(
            &relay,
            "mach-a",
            checkpoint('o', true),
            Arc::clone(&sync),
            false,
        )
        .await;
        let mut pulls = sync.pulls.subscribe();

        let pulls = tokio::time::timeout(
            Duration::from_secs(3600),
            pulls.wait_for(|pulls| pulls.len() >= 2),
        )
        .await
        .expect("a second pull in bounded (paused) time")
        .expect("fake alive")
        .clone();

        let (_, first_end) = pulls[0];
        let (second_start, _) = pulls[1];
        assert!(
            second_start >= first_end + RECORDED_SYNC_RETRY,
            "retried {:?} after the failed pull ended",
            second_start - first_end
        );
        a_task.abort();
    }

    /// Plan todo 12: A released the lease to B for a move, and B's import failed. B hands the
    /// reservation back without ever holding it, and A takes the lease again on its next query
    /// instead of staying paused (no machine running the supervisor) until someone moves it.
    #[tokio::test(start_paused = true)]
    async fn a_failed_move_hands_the_lease_back_and_the_old_holder_takes_it_again() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', false);
        let (a, a_task, _a_link, _) = store_client(&relay, "mach-a", last.clone()).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        let (b, b_task, b_link, _) = store_client(&relay, "mach-b", checkpoint('x', true)).await;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;

        assert!(a.release_to("mach-b").await, "A released to B");
        assert_eq!(relay.row().reserved_for.as_deref(), Some("mach-b"));
        let b_acquires = b_link.acquires().len();
        assert!(
            b.hand_back("mach-a", Some(last.id.as_str())).await,
            "B gave the reservation back"
        );
        let handed_back_at = relay.now();
        let row = relay.row();
        assert!(row.released);
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence),
            ("mach-b", fence + 1)
        );
        assert_eq!(row.reserved_for.as_deref(), Some("mach-a"));
        assert_eq!(
            row.checkpoint_id.as_deref(),
            Some(last.id.as_str()),
            "A's final checkpoint stays recorded"
        );
        assert!(
            held_fence(&b.state().role()).is_none(),
            "B never held the lease"
        );

        let retaken = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert_eq!(retaken, fence + 2);
        assert!(
            relay.now() < handed_back_at + lease::RESERVATION_SECS,
            "A took it on its next query, not after the reservation lapsed"
        );
        assert_eq!(relay.row().holder_machine_id, "mach-a");
        wait_role(&b, |r| names_holder(r, "mach-a")).await;
        assert!(held_fence(&b.state().role()).is_none());
        assert_eq!(
            b_link.acquires().len(),
            b_acquires + 1,
            "only the hand-back's acquire; B never took the row back itself"
        );
        a_task.abort();
        b_task.abort();
    }

    /// A standby that knew A as the holder names B once the supervisor moved there: its
    /// auto-acquire query names B, and that answer reaches its role (`hub status`).
    #[tokio::test(start_paused = true)]
    async fn a_standby_names_the_new_holder_after_a_move() {
        let relay = StoreRelay::new();
        let (a, a_task, _a_link, _) = store_client(&relay, "mach-a", checkpoint('f', false)).await;
        wait_role(&a, |r| held_fence(r).is_some()).await;
        let (c, c_task, c_link, _) = store_client(&relay, "mach-c", checkpoint('x', true)).await;
        wait_role(&c, |r| names_holder(r, "mach-a")).await;

        assert!(a.release_to("mach-b").await);
        relay.seed("mach-b", None);

        wait_role(&c, |r| names_holder(r, "mach-b")).await;
        assert_eq!(
            c_link.acquires().len(),
            1,
            "C only ever asked, it never acquired again"
        );
        a_task.abort();
        c_task.abort();
    }

    /// T12 follow-up: A released to B for a move and B died before taking the reservation (no
    /// hand-back). A names B while the reservation runs, then takes its own row back once the
    /// reservation lapsed unused instead of staying paused until a manual move.
    #[tokio::test(start_paused = true)]
    async fn a_holder_whose_move_target_never_took_the_lease_retakes_it_once_the_reservation_lapsed(
    ) {
        let relay = StoreRelay::new();
        let last = checkpoint('f', false);
        let (a, a_task, a_link, _) = store_client(&relay, "mach-a", last.clone()).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();

        assert!(a.release_to("mach-b").await);
        let released_at = relay.now();
        wait_role(&a, |r| names_holder(r, "mach-b")).await;
        assert!(
            relay.now() < released_at + lease::RESERVATION_SECS,
            "named while the reservation runs"
        );

        let retaken = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert_eq!(
            retaken, fence,
            "A's own row in the same epoch: the same fence"
        );
        assert!(
            relay.now() >= released_at + lease::RESERVATION_SECS,
            "not before the reservation lapsed"
        );
        assert!(
            relay.now() <= released_at + lease::RESERVATION_SECS + 2 * lease::RENEW_SECS,
            "within a query and an acquire cadence of the lapse"
        );
        let acquire = a_link.acquires().pop().expect("A acquired");
        assert_eq!(
            (acquire.checkpoint_id.as_deref(), acquire.force),
            (Some(last.id.as_str()), false)
        );
        assert_eq!(relay.row().holder_machine_id, "mach-a");
        a_task.abort();
    }

    /// Review MAJOR 1: A released to B, B took the reservation with its own state and released
    /// the lease again before A's next query saw it holding. A resumes naming B, so its acquire
    /// waits for the checkpoint gate: its pre-move checkpoint is stale and it never asks for the
    /// lease (it used to send an ungated acquire).
    #[tokio::test(start_paused = true)]
    async fn a_paused_holder_resuming_on_a_free_lease_acquires_only_through_the_checkpoint_gate() {
        let relay = StoreRelay::new();
        let (a, a_task, a_link, a_checkpoints) =
            store_client(&relay, "mach-a", checkpoint('f', false)).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert!(a.release_to("mach-b").await);
        let acquires = a_link.acquires().len();

        let b_state = checkpoint('b', false);
        let (dir, now) = (relay.dir.path(), relay.now());
        let taken = lease::lease_transaction(dir, |tx| {
            lease::acquire(
                tx,
                STORE_USER,
                lease::DEFAULT_SUPERVISOR_ID,
                "mach-b",
                now,
                Some(b_state.id.as_str()),
                false,
            )
        })
        .unwrap();
        assert_eq!(taken.fence, fence + 1);
        let released = lease::lease_transaction(dir, |tx| {
            lease::release(
                tx,
                STORE_USER,
                lease::DEFAULT_SUPERVISOR_ID,
                "mach-b",
                taken.fence,
                now,
                Some(b_state.id.as_str()),
            )
        });
        assert_eq!(released, Ok(true));

        wait_role(&a, |r| names_holder(r, "mach-b")).await;
        tokio::time::sleep(Duration::from_secs(lease::RENEW_SECS * 4)).await;
        assert_eq!(
            a_link.acquires().len(),
            acquires,
            "A asked the relay and never acquired"
        );
        assert!(held_fence(&a.state().role()).is_none());
        assert_eq!(
            a_checkpoints
                .block_reason()
                .map(|block| block.code().to_owned())
                .as_deref(),
            Some("CHECKPOINT_STALE")
        );
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence, row.released),
            ("mach-b", fence + 1, true)
        );
        a_task.abort();
    }

    /// T12 follow-up (review MINOR 1): B's hand-back was granted but none of its releases was
    /// answered, so B holds the lease at the relay without knowing it. B retries the release at
    /// its cadence, and A retakes the lease long before the grant's TTL and grace would lapse.
    #[tokio::test(start_paused = true)]
    async fn a_hand_back_whose_release_answer_is_lost_is_retried_until_the_relay_records_it() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', false);
        let (a, a_task, _a_link, _) = store_client(&relay, "mach-a", last.clone()).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        let (b, b_task, b_link, _) = store_client(&relay, "mach-b", checkpoint('x', true)).await;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;
        assert!(a.release_to("mach-b").await);

        *b_link.lose_releases.lock() = true;
        assert!(
            !b.hand_back("mach-a", Some(last.id.as_str())).await,
            "no release was answered"
        );
        let granted_at = relay.now();
        let row = relay.row();
        assert_eq!(
            (row.holder_machine_id.as_str(), row.fence, row.released),
            ("mach-b", fence + 1, false)
        );
        *b_link.lose_releases.lock() = false;

        let retaken = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert_eq!(retaken, fence + 2);
        assert!(
            relay.now() < granted_at + lease::TTL_SECS,
            "retaken long before the hand-back grant lapsed"
        );
        assert!(
            held_fence(&b.state().role()).is_none(),
            "B never ran the supervisor"
        );
        a_task.abort();
        b_task.abort();
    }

    /// Review M3: B's hand-back acquire never reached the relay, so B was granted nothing and
    /// must not pause. A retakes its own row at the same fence once the reservation lapsed; when
    /// A later dies, B still takes over (a paused B waited for a fence above A's forever).
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_hand_back_acquire_leaves_the_target_ready_to_fail_over() {
        let relay = StoreRelay::new();
        let last = checkpoint('f', false);
        let (a, a_task, _a_link, _) = store_client(&relay, "mach-a", last.clone()).await;
        let fence = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        let (b, b_task, b_link, _) = store_client(&relay, "mach-b", checkpoint('f', true)).await;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;
        assert!(a.release_to("mach-b").await);

        *b_link.lose_acquires.lock() = true;
        assert!(
            !b.hand_back("mach-a", Some(last.id.as_str())).await,
            "the acquire was never answered"
        );
        let retaken = held_fence(&wait_role(&a, |r| held_fence(r).is_some()).await).unwrap();
        assert_eq!(retaken, fence, "A retook its own row at the same fence");
        *b_link.lose_acquires.lock() = false;
        wait_role(&b, |r| names_holder(r, "mach-a")).await;

        a_task.abort();
        let expires_at = relay.row().expires_at;
        let taken = held_fence(&wait_role(&b, |r| held_fence(r).is_some()).await).unwrap();
        assert!(taken > fence);
        assert!(
            relay.now() >= expires_at + lease::GRACE_SECS,
            "only once A's lease lapsed"
        );
        assert_eq!(relay.row().holder_machine_id, "mach-b");
        b_task.abort();
    }

    async fn a_stale_fence_stand_down_case() {
        use crate::agent_control::fence::SupervisorFenceSource;
        let relay = FakeRelay::new(Some(true));
        let hub = Arc::new(FakeHub::default());
        let (clock, _) = test_clock();
        let (handle, task) = spawn_supervisor_lease_client(
            config(clock, Some("acct"), None),
            Arc::clone(&relay),
            Arc::clone(&hub),
        )
        .await;
        wait_role(&handle, |r| *r == Role::Holder { fence: 7 }).await;

        SupervisorFenceSource::stand_down(handle.state());

        wait_role(&handle, |r| *r == Role::standby_unknown()).await;
        // Several renew periods later (paused time): nothing renewed, re-acquired or restarted.
        tokio::time::sleep(VALID_FOR * 3).await;
        assert_eq!(handle.state().role(), Role::standby_unknown());
        assert!(!handle.is_holder_now());
        assert_eq!(handle.current_fence(), 0);
        let sent = relay.sent.lock();
        let released = sent
            .iter()
            .position(|(_, r)| {
                matches!(
                    r,
                    SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
                        fence: 7,
                        ..
                    })
                )
            })
            .expect("the stale fence was released");
        assert!(
            sent[released + 1..]
                .iter()
                .all(|(_, r)| matches!(r, SupervisorLeaseRequest::SupervisorLeaseQuery(_))),
            "no renew or acquire after the release: {:?}",
            &sent[released..]
        );
        drop(sent);
        let events = hub.events.lock();
        let stopped = events
            .iter()
            .position(|e| *e == Some(StandDownReason::Released))
            .expect("the hub was stood down by the release");
        assert!(
            events[stopped..].iter().all(Option::is_some),
            "the hub was never started again"
        );
        drop(events);
        task.abort();
    }

    /// A relay's bot registry answering scripted holder lookups.
    struct ScriptedBots {
        bots: bool,
        holder: Mutex<Option<crate::remote::protocol::SupervisorBotHolder>>,
        outcome: crate::remote::protocol::SupervisorBotOutcome,
        reason_code: Option<String>,
        /// Answer with another request id (a reply to a different call).
        wrong_id: bool,
        /// Omit the `bot` entry from an `Ok` ack.
        missing_bot: bool,
        /// Answer with another supervisor id in the `bot` entry.
        bot_supervisor_id: Option<String>,
        lookups: Mutex<Vec<String>>,
        capability: watch::Sender<Option<bool>>,
    }

    impl ScriptedBots {
        fn new(bots: bool) -> Self {
            Self {
                bots,
                holder: Mutex::new(None),
                outcome: crate::remote::protocol::SupervisorBotOutcome::Ok,
                reason_code: None,
                wrong_id: false,
                missing_bot: false,
                bot_supervisor_id: None,
                lookups: Mutex::new(Vec::new()),
                capability: watch::channel(Some(true)).0,
            }
        }
    }

    #[async_trait::async_trait]
    impl LeaseTransport for ScriptedBots {
        fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
            self.capability.subscribe()
        }

        fn bots_capable(&self) -> bool {
            self.bots
        }

        async fn call(
            &self,
            _request: SupervisorLeaseRequest,
        ) -> Result<SupervisorLeaseAck, LeaseCallError> {
            panic!("a holder lookup never sends a lease frame");
        }

        async fn bot_call(
            &self,
            request: crate::remote::protocol::SupervisorBotRequest,
        ) -> Result<crate::remote::protocol::SupervisorBotAck, LeaseCallError> {
            use crate::remote::protocol::{SupervisorBotEntry, SupervisorBotRequest};
            if !self.bots {
                return Err(LeaseCallError::Unsupported);
            }
            let SupervisorBotRequest::SupervisorHolderLookup(lookup) = request else {
                panic!("only holder lookups are sent");
            };
            self.lookups.lock().push(lookup.supervisor_id.clone());
            let bot = (!self.missing_bot).then(|| SupervisorBotEntry {
                supervisor_id: self
                    .bot_supervisor_id
                    .clone()
                    .unwrap_or(lookup.supervisor_id),
                name: "Work".into(),
                created_at: Some(1),
                holder: self.holder.lock().clone(),
                hosted_by: Vec::new(),
            });
            Ok(crate::remote::protocol::SupervisorBotAck {
                request_id: if self.wrong_id {
                    "someone-else".into()
                } else {
                    lookup.request_id
                },
                outcome: self.outcome,
                bots: None,
                bot,
                reason_code: self.reason_code.clone(),
                conflict: None,
                claim_revision: None,
            })
        }
    }

    fn bot_holder(machine: &str) -> crate::remote::protocol::SupervisorBotHolder {
        crate::remote::protocol::SupervisorBotHolder {
            machine_id: machine.into(),
            label: Some(format!("{machine} label")),
            fence: 3,
            expires_in_secs: 30,
        }
    }

    /// A machine that does not host `work` finds its holder through the relay, keeps it until
    /// the lease would run out, and asks again after the holder refused it as not hosted.
    #[tokio::test(start_paused = true)]
    async fn a_holder_lookup_is_cached_until_a_not_hosted_refusal_or_its_lease_end() {
        let work = SupervisorId::parse("work").unwrap();
        let relay = ScriptedBots::new(true);
        *relay.holder.lock() = Some(bot_holder("mach-b"));
        let lookup = HolderLookup::new();
        let first = lookup.holder(&relay, &work).await.unwrap().unwrap();
        assert_eq!(first.machine_id, "mach-b");
        assert_eq!(lookup.holder(&relay, &work).await.unwrap(), Some(first));
        assert_eq!(relay.lookups.lock().len(), 1, "answered from the cache");

        *relay.holder.lock() = Some(bot_holder("mach-c"));
        assert!(!lookup.note_refusal(&work, "STALE_SUPERVISOR_FENCE"));
        assert_eq!(relay.lookups.lock().len(), 1);
        assert!(lookup.note_refusal(&work, "SUPERVISOR_NOT_HOSTED"));
        let moved = lookup.holder(&relay, &work).await.unwrap().unwrap();
        assert_eq!(moved.machine_id, "mach-c");
        assert_eq!(relay.lookups.lock().len(), 2);

        // Past the lease the relay named, the holder is asked for again.
        tokio::time::advance(Duration::from_secs(31)).await;
        *relay.holder.lock() = None;
        assert_eq!(lookup.holder(&relay, &work).await.unwrap(), None);
        assert_eq!(relay.lookups.lock().as_slice(), ["work", "work", "work"]);
    }

    /// A v1 relay cannot name the holder of another bot: `SUPERVISOR_RELAY_TOO_OLD`; for
    /// `default` the lookup is simply empty (the v1 lease path still serves it).
    #[tokio::test]
    async fn a_holder_lookup_on_a_v1_relay_is_too_old_for_another_bot_only() {
        let relay = ScriptedBots::new(false);
        let lookup = HolderLookup::new();
        let refused = lookup
            .holder(&relay, &SupervisorId::parse("work").unwrap())
            .await
            .unwrap_err();
        assert_eq!(
            refused.code,
            crate::daemon::supervisor_lease_role::SUPERVISOR_RELAY_TOO_OLD
        );
        assert_eq!(
            lookup.holder(&relay, &SupervisorId::default()).await,
            Ok(None)
        );
    }

    /// malformed_input / misleading_success_output: a refusal carries the relay's code, and an
    /// ack for another request id is never taken as this bot's holder.
    #[tokio::test]
    async fn a_refused_or_mismatched_holder_lookup_names_no_holder() {
        let work = SupervisorId::parse("work").unwrap();
        let mut relay = ScriptedBots::new(true);
        relay.outcome = crate::remote::protocol::SupervisorBotOutcome::Refused;
        relay.reason_code = Some("SUPERVISOR_UNKNOWN".into());
        *relay.holder.lock() = Some(bot_holder("mach-b"));
        let lookup = HolderLookup::new();
        assert_eq!(
            lookup.holder(&relay, &work).await.unwrap_err().code,
            "SUPERVISOR_UNKNOWN"
        );
        relay.outcome = crate::remote::protocol::SupervisorBotOutcome::Ok;
        relay.wrong_id = true;
        assert_eq!(
            lookup.holder(&relay, &work).await.unwrap_err().code,
            SUPERVISOR_HOLDER_UNREACHABLE
        );
        relay.wrong_id = false;
        assert_eq!(
            lookup
                .holder(&relay, &work)
                .await
                .unwrap()
                .unwrap()
                .machine_id,
            "mach-b"
        );
        // An Ok ack without `bot` or naming another supervisor must fail unreachable,
        // never read as "no holder", and drop any cached entry.
        relay.missing_bot = true;
        assert_eq!(
            lookup.holder(&relay, &work).await,
            Ok(Some(bot_holder("mach-b"))),
            "still cached until expired or invalidated"
        );
        assert!(lookup.note_refusal(&work, "SUPERVISOR_NOT_HOSTED"));
        assert_eq!(
            lookup.holder(&relay, &work).await.unwrap_err().code,
            SUPERVISOR_HOLDER_UNREACHABLE
        );
        relay.missing_bot = false;
        relay.bot_supervisor_id = Some("other".into());
        assert_eq!(
            lookup.holder(&relay, &work).await.unwrap_err().code,
            SUPERVISOR_HOLDER_UNREACHABLE
        );
        relay.bot_supervisor_id = None;
        // `expires_in_secs == u64::MAX` must not panic on Instant arithmetic and skips caching.
        let mut huge = bot_holder("mach-c");
        huge.expires_in_secs = u64::MAX;
        *relay.holder.lock() = Some(huge.clone());
        assert_eq!(lookup.holder(&relay, &work).await, Ok(Some(huge)));
        let calls_after_huge = relay.lookups.lock().len();
        *relay.holder.lock() = Some(bot_holder("mach-d"));
        assert_eq!(
            lookup
                .holder(&relay, &work)
                .await
                .unwrap()
                .unwrap()
                .machine_id,
            "mach-d"
        );
        assert_eq!(relay.lookups.lock().len(), calls_after_huge + 1);
    }
}
