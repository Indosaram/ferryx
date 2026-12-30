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
pub const IDLE_CHECK: Duration = Duration::from_secs(20);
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
pub const RECORDED_SYNC_RETRY: Duration =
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn cache_holder_for_test(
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

pub struct StateInner {
    account: Option<String>,
    pub machine_id: String,
    /// The one bot this client leases (the machine's hosted bot).
    supervisor: SupervisorId,
    /// Validity of one grant counted from its request's send time (TTL - margin).
    valid_for: Duration,
    machine: parking_lot::Mutex<RoleMachine>,
    role_tx: watch::Sender<Role>,
    pub clock: LeaseClock,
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
    pub checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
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
    pub inner: Arc<StateInner>,
}

impl SupervisorLeaseState {
    pub fn new(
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
    pub fn alert_after(&self) -> Option<Duration> {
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
    pub fn reporter_rank(&self) -> usize {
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
    pub fn note_ack(&self, ack: &SupervisorLeaseAck) {
        self.note_lease_peers(ack);
        self.note_relay_view(ack);
        self.inner.acked.store(true, Ordering::SeqCst);
    }

    /// Keeps the lease-capable machines of `ack`; an ack without them changes nothing.
    pub fn note_lease_peers(&self, ack: &SupervisorLeaseAck) {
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
    pub fn note_acquire_ack(&self, ack: &SupervisorLeaseAck) {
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
    pub fn handle(&self, event: Event) -> Vec<Action> {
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
pub enum LeaseCommand {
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
pub fn adopt_handed_lease(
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
    pub checkpoints: Arc<crate::supervisor_checkpoint::CheckpointState>,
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
                tracing::debug!(checkpoint = %recorded, elapsed = ?now.elapsed(), "the recorded checkpoint was pulled");
                *self.sync_retry.lock() = None;
                self.checkpoints.set_local(Some(stored));
                true
            }
            _ => {
                // The window opens when the pull gave up, not when it began: a pull that ran
                // longer than the window must not be repeated at once.
                let failed_at = tokio::time::Instant::now();
                tracing::debug!(checkpoint = %recorded, elapsed = ?(failed_at - now), "the recorded checkpoint was not pulled");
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
