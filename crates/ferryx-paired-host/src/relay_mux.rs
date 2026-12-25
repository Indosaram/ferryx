//! Per-host client registry for multiplexed Noise-encrypted gateway tunnels (`FXMUX1`).
//!
//! One live [`RelayMuxClient`] per `(host_id, generation)` carries every paired HTTP request,
//! terminal WebSocket, and DAG watch over a single encrypted session. Concurrent callers
//! coalesce onto one dial; an older daemon that answers HTTP 400 to `FXMUX1` is remembered per
//! `(host_id, generation)` and falls back to the legacy one-session-per-stream path.
//!
//! A mux to a host that speaks `FXMUX2` runs on a resumable stream that [`super::resume_link`]
//! keeps attached, so a dropped or replaced connection does not end its channels.
//!
//! Each host has a second mux of the same kind for transfers ([`MuxLane::Bulk`]).

use super::direct_metrics::{DirectFailureReason, DirectSide, GLOBAL_DIRECT_METRICS};
use super::path_select::AttachPath;
use super::resume_link::{self, OpenError, Redial};
use crate::client_error::ClientError;
pub use ferryx_remote_core::attached_via::{set_home_currency, DialedVia, HomeCurrency};
use ferryx_remote_core::home_relay::HomeRelay;
use ferryx_remote_core::relay_mux::{
    MuxHandshakeError, RelayMuxClient, RelayMuxStream, ResumeDenial, ResumeReply,
    RELAY_MUX_PING_INTERVAL, RELAY_MUX_SILENCE_LIMIT,
};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long a transport failure during the mux handshake keeps a generation on the legacy
/// tunnel before the mux is dialed again.
const TRANSIENT_LEGACY_PIN: Duration = Duration::from_secs(60);

/// How long a host generation that refused `FXMUX2` is dialed with `FXMUX1` only.
const RESUME_SKIP: Duration = Duration::from_secs(600);

/// How long a bulk mux may go without a channel before it is closed, and how often that is checked.
const BULK_IDLE_LIMIT: Duration = Duration::from_secs(60);
const BULK_IDLE_CHECK: Duration = Duration::from_secs(5);

/// Initial cooldown after a `Relay` mux is established before trying to promote to a faster path.
pub const RELAY_PROMOTE_BASE: Duration = Duration::from_secs(30);
/// Upper bound on the exponential backoff between failed promotion attempts.
pub const RELAY_PROMOTE_MAX: Duration = Duration::from_secs(300);

/// Cooldown before the next promotion attempt (`30s, 60s, 120s, 240s, 300s`).
pub fn promote_backoff(failures: u32) -> Duration {
    let shift = failures.min(4);
    (RELAY_PROMOTE_BASE * (1u32 << shift)).min(RELAY_PROMOTE_MAX)
}

/// Pings sent over each side of a promotion comparison, and how long their answers count.
const PROMOTION_PINGS: usize = 5;
const PROMOTION_PING_LIMIT: Duration = Duration::from_secs(5);

/// The median round trips that refused a route; `None` for a side that answered no ping.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlowerThanRelay {
    pub candidate: Option<Duration>,
    pub relay: Option<Duration>,
}

pub(crate) async fn median_rtt(mux: &RelayMuxClient) -> Option<Duration> {
    let mut rtts = mux.measure_rtt(PROMOTION_PINGS, PROMOTION_PING_LIMIT).await;
    rtts.sort_unstable();
    let middle = rtts.len() / 2;
    let upper = *rtts.get(middle)?;
    Some(if rtts.len() % 2 == 1 {
        upper
    } else {
        (rtts[middle - 1] + upper) / 2
    })
}

/// Why `candidate` may not replace the live `relay` mux, if it may not (D20): it answers nothing,
/// or it is slower than both 1.25 times the relay and 10 ms more than it. A relay that answers no
/// ping cannot be compared with.
pub(crate) async fn slower_than_relay(
    relay: &RelayMuxClient,
    candidate: impl Future<Output = Option<Duration>>,
) -> Option<SlowerThanRelay> {
    let (relay, candidate) = tokio::join!(median_rtt(relay), candidate);
    let accepted = candidate.is_some_and(|candidate| {
        relay.is_none_or(|relay| {
            candidate <= relay.mul_f64(1.25).max(relay + Duration::from_millis(10))
        })
    });
    (!accepted).then_some(SlowerThanRelay { candidate, relay })
}

/// The live relay mux of `host_id`, if it has one.
pub(crate) fn live_relay_client(host_id: &str) -> Option<Arc<RelayMuxClient>> {
    let reg = GLOBAL_RELAY_MUXES.lock().unwrap_or_else(|p| p.into_inner());
    reg.live
        .iter()
        .find(|(k, slot)| {
            k.host_id == host_id
                && slot.entry.current_path() == AttachPath::Relay
                && slot.entry.client.is_live()
        })
        .map(|(_, slot)| Arc::clone(&slot.entry.client))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MuxKey {
    pub host_id: String,
    pub generation: u64,
}

#[derive(Clone)]
pub struct MuxEntry {
    pub client: Arc<RelayMuxClient>,
    /// The route the mux was dialed over; see [`Self::current_via`].
    pub path: AttachPath,
    /// The home node a `Relay` tunnel was dialed on; `None` for the canonical relay.
    pub home: Option<HomeRelay>,
    pub direct_epoch: Option<u64>,
}

impl MuxEntry {
    /// How the session carrying the mux now was dialed: a resumable one moves between routes.
    fn current_via(&self) -> DialedVia {
        self.client.attached_via().unwrap_or_else(|| DialedVia {
            path: self.path,
            home: self.home.clone(),
            direct_epoch: self.direct_epoch,
        })
    }

    pub fn current_path(&self) -> AttachPath {
        self.current_via().path
    }

    /// Whether a relay tunnel still ends at the origin and epoch its host is dialed on now.
    fn is_current(&self, host_id: &str) -> bool {
        self.current_via().is_current(host_id)
    }
}

#[derive(Clone)]
enum DialOutcome {
    Ready(MuxEntry, u64),
    Unsupported,
    Failed(ClientError),
}

/// Why a generation is answered over the legacy per-stream tunnel without dialing the mux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyPin {
    /// The daemon answered that it cannot multiplex; holds for the whole generation.
    Unsupported,
    /// The handshake broke in transport, which proves nothing about the daemon: the pin only
    /// spares later requests the doomed dial for a while, then the mux is tried again.
    Until(Instant),
}

impl LegacyPin {
    fn holds(self, now: Instant) -> bool {
        match self {
            Self::Unsupported => true,
            Self::Until(deadline) => now < deadline,
        }
    }
}

#[derive(Clone)]
struct LiveSlot {
    entry: MuxEntry,
    id: u64,
    /// A mux to a paired host is reason to watch for local network changes.
    _local_route: watch::Receiver<u64>,
}

#[derive(Debug, Clone, Copy)]
struct PromoteState {
    next_promote_at: Instant,
    failures: u32,
}

struct PromotingSlot {
    base_slot_id: u64,
    direct_only: bool,
    done: watch::Receiver<Option<Option<AttachPath>>>,
}

struct Registry {
    live: HashMap<MuxKey, LiveSlot>,
    dialing: HashMap<MuxKey, watch::Receiver<Option<DialOutcome>>>,
    legacy_no_mux: HashMap<MuxKey, LegacyPin>,
    promote: HashMap<MuxKey, PromoteState>,
    promoting: HashMap<MuxKey, PromotingSlot>,
    /// Until when a host generation is not offered `FXMUX2` again.
    no_resume: HashMap<MuxKey, tokio::time::Instant>,
    /// Muxes a promotion took out of `live`, which their open channels still hold.
    replaced: Vec<(MuxKey, Weak<RelayMuxClient>)>,
    next_slot_id: u64,
}

impl Registry {
    fn new() -> Self {
        Self {
            live: HashMap::new(),
            dialing: HashMap::new(),
            legacy_no_mux: HashMap::new(),
            promote: HashMap::new(),
            promoting: HashMap::new(),
            no_resume: HashMap::new(),
            replaced: Vec::new(),
            next_slot_id: 0,
        }
    }

    fn alloc_slot_id(&mut self) -> u64 {
        self.next_slot_id = self.next_slot_id.wrapping_add(1);
        if self.next_slot_id == 0 {
            self.next_slot_id = 1;
        }
        self.next_slot_id
    }

    /// Takes out the replaced muxes of the matching generations that channels still hold.
    fn take_replaced(&mut self, matches: impl Fn(&MuxKey) -> bool) -> Vec<Arc<RelayMuxClient>> {
        let mut taken = Vec::new();
        self.replaced.retain(|(key, mux)| {
            let Some(mux) = mux.upgrade() else {
                return false;
            };
            if matches(key) {
                taken.push(mux);
                false
            } else {
                true
            }
        });
        taken
    }
}

#[derive(Clone)]
enum RegistryRef {
    Global(MuxLane),
    #[cfg(test)]
    Local(Arc<Mutex<Registry>>),
}

impl RegistryRef {
    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        match self {
            Self::Global(lane) => lane.registry().lock().unwrap_or_else(|p| p.into_inner()),
            #[cfg(test)]
            Self::Local(reg) => reg.lock().unwrap_or_else(|p| p.into_inner()),
        }
    }
}

/// Exclusive permit for one in-flight background promotion dial of a live `Relay` mux.
///
/// Dropping the permit without calling [`Self::finish`] (e.g. task cancellation or panic) clears
/// the in-flight marker and advances the promotion backoff if the same `Relay` mux is still live.
pub struct PromotePermit {
    registry: RegistryRef,
    key: MuxKey,
    base_slot_id: u64,
    direct_only: bool,
    done_tx: Option<watch::Sender<Option<Option<AttachPath>>>>,
    active: bool,
}

impl PromotePermit {
    /// Completes the promotion attempt with the newly dialed faster mux (`Some`) or failure
    /// (`None`). Returns the promoted [`AttachPath`] only when the registry's live entry was
    /// actually swapped from the original slot to the faster path.
    pub fn finish(self, outcome: Option<(Arc<RelayMuxClient>, AttachPath)>) -> Option<AttachPath> {
        self.finish_with_epoch(outcome.map(|(client, path)| (client, path, None)))
    }

    pub fn finish_with_epoch(
        self,
        outcome: Option<(Arc<RelayMuxClient>, AttachPath, Option<u64>)>,
    ) -> Option<AttachPath> {
        self.finish_with_epoch_at(outcome, Instant::now())
    }

    /// [`Self::finish`] for a relay promotion: the dialed mux replaces the live relay mux only if
    /// it is about as fast. A refusal is a failed attempt and backs off like one.
    pub async fn finish_if_as_fast(
        self,
        dialed: Option<(Arc<RelayMuxClient>, AttachPath, Option<u64>)>,
    ) -> Option<AttachPath> {
        let Some((candidate, path, direct_epoch)) = dialed else {
            return self.finish(None);
        };
        let relay = self
            .registry
            .lock()
            .live
            .get(&self.key)
            .filter(|slot| slot.id == self.base_slot_id && slot.entry.client.is_live())
            .map(|slot| Arc::clone(&slot.entry.client));
        if let Some(relay) = relay {
            if let Some(refusal) = slower_than_relay(&relay, median_rtt(&candidate)).await {
                let host_id = &self.key.host_id;
                GLOBAL_DIRECT_METRICS.record_attempt(DirectSide::Client, host_id);
                GLOBAL_DIRECT_METRICS.record_failure(
                    DirectSide::Client,
                    host_id,
                    DirectFailureReason::SlowerThanRelay,
                );
                tracing::info!(
                    host_id = %host_id,
                    generation = self.key.generation,
                    path = ?path,
                    candidate_rtt = ?refusal.candidate,
                    relay_rtt = ?refusal.relay,
                    "route is slower than the relay; keeping the paired host mux on the relay"
                );
                candidate.mark_dead();
                return self.finish(None);
            }
        }
        self.finish_with_epoch(Some((candidate, path, direct_epoch)))
    }

    pub fn finish_at(
        self,
        outcome: Option<(Arc<RelayMuxClient>, AttachPath)>,
        now: Instant,
    ) -> Option<AttachPath> {
        self.finish_with_epoch_at(outcome.map(|(client, path)| (client, path, None)), now)
    }

    pub fn finish_with_epoch_at(
        mut self,
        outcome: Option<(Arc<RelayMuxClient>, AttachPath, Option<u64>)>,
        now: Instant,
    ) -> Option<AttachPath> {
        self.active = false;
        let (promoted_path, obsolete_client) = {
            let mut reg = self.registry.lock();
            if reg
                .promoting
                .get(&self.key)
                .is_some_and(|p| p.base_slot_id == self.base_slot_id)
            {
                reg.promoting.remove(&self.key);
            }
            let still_same_base = reg.live.get(&self.key).is_some_and(|slot| {
                slot.id == self.base_slot_id
                    && slot.entry.client.is_live()
                    && if self.direct_only {
                        slot.entry.current_path() != AttachPath::Direct
                    } else {
                        slot.entry.current_path() == AttachPath::Relay
                    }
            });
            let accepted_target = |path: AttachPath| {
                if self.direct_only {
                    path == AttachPath::Direct
                } else {
                    path != AttachPath::Relay
                }
            };
            match (still_same_base, outcome) {
                (true, Some((client, path, direct_epoch)))
                    if accepted_target(path) && client.is_live() =>
                {
                    let new_id = reg.alloc_slot_id();
                    let old = reg.live.insert(
                        self.key.clone(),
                        LiveSlot {
                            entry: MuxEntry {
                                client,
                                path,
                                home: None,
                                direct_epoch,
                            },
                            id: new_id,
                            _local_route: super::local_route::subscribe(),
                        },
                    );
                    reg.promote.remove(&self.key);
                    if let Some(old) = &old {
                        reg.replaced.retain(|(_, mux)| mux.strong_count() > 0);
                        reg.replaced
                            .push((self.key.clone(), Arc::downgrade(&old.entry.client)));
                    }
                    (Some(path), old.map(|slot| slot.entry.client))
                }
                (true, failed) => {
                    let state = reg.promote.entry(self.key.clone()).or_insert(PromoteState {
                        next_promote_at: now,
                        failures: 0,
                    });
                    state.failures = state.failures.saturating_add(1);
                    state.next_promote_at = now + promote_backoff(state.failures);
                    (None, failed.map(|(client, _, _)| client))
                }
                (false, stale) => (None, stale.map(|(client, _, _)| client)),
            }
        };

        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(Some(promoted_path));
        }

        if let Some(client) = obsolete_client {
            if promoted_path.is_some() {
                // Dropping the registry's `Arc` keeps open `RelayMuxStream`s running; once the
                // last stream drops (or immediately if idle), `RelayMuxClient::drop` marks the
                // writer queue dead so the writer task and socket exit cleanly without leaking.
                drop(client);
            } else {
                // Discarded newly dialed mux (evicted/changed during dial or invalid target path).
                client.mark_dead();
            }
        }

        promoted_path
    }
}

impl Drop for PromotePermit {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        {
            let mut reg = self.registry.lock();
            if reg
                .promoting
                .get(&self.key)
                .is_some_and(|p| p.base_slot_id == self.base_slot_id)
            {
                reg.promoting.remove(&self.key);
                let still_same_base = reg.live.get(&self.key).is_some_and(|slot| {
                    slot.id == self.base_slot_id
                        && slot.entry.client.is_live()
                        && if self.direct_only {
                            slot.entry.current_path() != AttachPath::Direct
                        } else {
                            slot.entry.current_path() == AttachPath::Relay
                        }
                });
                if still_same_base {
                    let now = Instant::now();
                    let state = reg.promote.entry(self.key.clone()).or_insert(PromoteState {
                        next_promote_at: now,
                        failures: 0,
                    });
                    state.failures = state.failures.saturating_add(1);
                    state.next_promote_at = now + promote_backoff(state.failures);
                }
            }
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(Some(None));
        }
    }
}

static GLOBAL_RELAY_MUXES: LazyLock<Mutex<Registry>> =
    LazyLock::new(|| Mutex::new(Registry::new()));
static GLOBAL_BULK_MUXES: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::new()));

/// Which of a host's two muxes a channel goes on (D21): transfers have their own connection, so
/// they do not hold up the terminals and requests behind them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxLane {
    Interactive,
    Bulk,
}

impl MuxLane {
    const ALL: [Self; 2] = [Self::Interactive, Self::Bulk];

    fn registry(self) -> &'static Mutex<Registry> {
        match self {
            Self::Interactive => &GLOBAL_RELAY_MUXES,
            Self::Bulk => &GLOBAL_BULK_MUXES,
        }
    }
}

pub fn mux_enabled() -> bool {
    !matches!(
        std::env::var("FERRYX_RELAY_MUX").as_deref(),
        Ok("0" | "false" | "FALSE")
    )
}

pub fn active_path(host_id: &str) -> Option<AttachPath> {
    let reg = GLOBAL_RELAY_MUXES.lock().unwrap_or_else(|p| p.into_inner());
    reg.live
        .iter()
        .find(|(k, slot)| k.host_id == host_id && slot.entry.client.is_live())
        .map(|(_, slot)| slot.entry.current_path())
}

/// True when `host_id` currently has a live mux client attached over `AttachPath::Direct`.
pub fn is_direct_live(host_id: &str) -> bool {
    let reg = GLOBAL_RELAY_MUXES.lock().unwrap_or_else(|p| p.into_inner());
    reg.live.iter().any(|(k, slot)| {
        let client = &slot.entry.client;
        k.host_id == host_id
            && slot.entry.current_path() == AttachPath::Direct
            && client.is_live()
            && !client.is_detached()
    })
}

pub enum DirectPromotionAction {
    AlreadyDirect,
    NotNeeded,
    Backoff,
    Wait(watch::Receiver<Option<Option<AttachPath>>>),
    Dial(PromotePermit),
}

/// Claims or joins a `Direct`-only promotion for `key` when a live non-`Direct` mux (`Relay` or
/// `SshForward`) exists and its direct promotion cooldown has elapsed.
pub fn begin_or_wait_direct_promotion(lane: MuxLane, key: &MuxKey) -> DirectPromotionAction {
    begin_or_wait_direct_promotion_at(RegistryRef::Global(lane), key, Instant::now())
}

#[cfg(test)]
fn begin_or_wait_direct_promotion_in(
    registry: &Arc<Mutex<Registry>>,
    key: &MuxKey,
    now: Instant,
) -> DirectPromotionAction {
    begin_or_wait_direct_promotion_at(RegistryRef::Local(Arc::clone(registry)), key, now)
}

fn begin_or_wait_direct_promotion_at(
    registry: RegistryRef,
    key: &MuxKey,
    now: Instant,
) -> DirectPromotionAction {
    let mut reg = registry.lock();
    let Some(slot) = reg.live.get(key) else {
        return DirectPromotionAction::NotNeeded;
    };
    if !slot.entry.client.is_live() {
        return DirectPromotionAction::NotNeeded;
    }
    if slot.entry.current_path() == AttachPath::Direct {
        // Between attachments the stream picks its next route itself.
        return if slot.entry.client.is_detached() {
            DirectPromotionAction::NotNeeded
        } else {
            DirectPromotionAction::AlreadyDirect
        };
    }
    let slot_id = slot.id;
    if let Some(in_flight) = reg.promoting.get(key) {
        return DirectPromotionAction::Wait(in_flight.done.clone());
    }
    if let Some(next_at) = reg.promote.get(key).map(|state| state.next_promote_at) {
        if now < next_at {
            return DirectPromotionAction::Backoff;
        }
    }
    let (tx, rx) = watch::channel(None);
    reg.promoting.insert(
        key.clone(),
        PromotingSlot {
            base_slot_id: slot_id,
            direct_only: true,
            done: rx,
        },
    );
    drop(reg);
    DirectPromotionAction::Dial(PromotePermit {
        registry,
        key: key.clone(),
        base_slot_id: slot_id,
        direct_only: true,
        done_tx: Some(tx),
        active: true,
    })
}

/// Claims the exclusive background promotion slot for `key` if it currently holds a live `Relay`
/// mux whose promotion cooldown has elapsed and no promotion dial is already in flight.
pub fn try_begin_promotion(lane: MuxLane, key: &MuxKey) -> Option<PromotePermit> {
    try_begin_promotion_at(RegistryRef::Global(lane), key, Instant::now())
}

#[cfg(test)]
fn try_begin_promotion_in(
    registry: &Arc<Mutex<Registry>>,
    key: &MuxKey,
    now: Instant,
) -> Option<PromotePermit> {
    try_begin_promotion_at(RegistryRef::Local(Arc::clone(registry)), key, now)
}

fn try_begin_promotion_at(
    registry: RegistryRef,
    key: &MuxKey,
    now: Instant,
) -> Option<PromotePermit> {
    let (base_slot_id, done_tx) = {
        let mut reg = registry.lock();
        let slot = reg.live.get(key)?;
        if slot.entry.current_path() != AttachPath::Relay || !slot.entry.client.is_live() {
            return None;
        }
        let slot_id = slot.id;
        if reg.promoting.contains_key(key) {
            return None;
        }
        match reg.promote.get(key).map(|state| state.next_promote_at) {
            Some(next_at) if now < next_at => return None,
            Some(_) => {}
            None => {
                reg.promote.insert(
                    key.clone(),
                    PromoteState {
                        next_promote_at: now + promote_backoff(0),
                        failures: 0,
                    },
                );
                return None;
            }
        }
        let (tx, rx) = watch::channel(None);
        reg.promoting.insert(
            key.clone(),
            PromotingSlot {
                base_slot_id: slot_id,
                direct_only: false,
                done: rx,
            },
        );
        (slot_id, tx)
    };
    Some(PromotePermit {
        registry,
        key: key.clone(),
        base_slot_id,
        direct_only: false,
        done_tx: Some(done_tx),
        active: true,
    })
}

fn evict_host_in(registry: &Mutex<Registry>, host_id: &str) {
    let removed: Vec<Arc<RelayMuxClient>> = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.legacy_no_mux.retain(|k, _| k.host_id != host_id);
        reg.no_resume.retain(|k, _| k.host_id != host_id);
        reg.promote.retain(|k, _| k.host_id != host_id);
        reg.promoting.retain(|k, _| k.host_id != host_id);
        let keys: Vec<MuxKey> = reg
            .live
            .keys()
            .filter(|k| k.host_id == host_id)
            .cloned()
            .collect();
        let mut removed = reg.take_replaced(|k| k.host_id == host_id);
        removed.extend(
            keys.into_iter()
                .filter_map(|k| reg.live.remove(&k).map(|slot| slot.entry.client)),
        );
        removed
    };
    for client in removed {
        client.mark_dead();
    }
}

pub fn evict_host(host_id: &str) {
    for lane in MuxLane::ALL {
        evict_host_in(lane.registry(), host_id);
    }
}

fn evict_generation_in(registry: &Mutex<Registry>, host_id: &str, generation: u64) {
    let key = MuxKey {
        host_id: host_id.to_owned(),
        generation,
    };
    let removed = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        // A generation that was pinned to the legacy tunnel because a handshake broke must be
        // allowed to try the mux again once the caller has decided to discard this generation:
        // otherwise one transient transport failure keeps the host off the mux until the daemon
        // restarts or re-pairs.
        reg.legacy_no_mux.remove(&key);
        reg.no_resume.remove(&key);
        reg.promote.remove(&key);
        reg.promoting.remove(&key);
        let mut removed = reg.take_replaced(|replaced| *replaced == key);
        removed.extend(reg.live.remove(&key).map(|slot| slot.entry.client));
        removed
    };
    for client in removed {
        client.mark_dead();
    }
}

pub fn evict_generation(host_id: &str, generation: u64) {
    for lane in MuxLane::ALL {
        evict_generation_in(lane.registry(), host_id, generation);
    }
}

fn evict_generation_if_dead_in(registry: &Mutex<Registry>, host_id: &str, generation: u64) -> bool {
    let key = MuxKey {
        host_id: host_id.to_owned(),
        generation,
    };
    let removed = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        if reg
            .live
            .get(&key)
            .is_some_and(|slot| slot.entry.client.is_live())
        {
            return false;
        }
        reg.legacy_no_mux.remove(&key);
        reg.promote.remove(&key);
        reg.promoting.remove(&key);
        reg.live.remove(&key).map(|slot| slot.entry)
    };
    if let Some(entry) = removed {
        entry.client.mark_dead();
    }
    true
}

/// Evicts `(host_id, generation)` ONLY when its live mux is already dead (or absent).
/// Prevents a single channel's clean EOF/reset on a healthy mux from killing every other
/// multiplexed terminal stream sharing that connection.
pub fn evict_generation_if_dead(lane: MuxLane, host_id: &str, generation: u64) -> bool {
    evict_generation_if_dead_in(lane.registry(), host_id, generation)
}

fn evict_dead_slot_in(
    registry: &Mutex<Registry>,
    host_id: &str,
    generation: u64,
    slot_id: u64,
) -> Option<Option<u64>> {
    let key = MuxKey {
        host_id: host_id.to_owned(),
        generation,
    };
    let removed = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = reg.live.get(&key) else {
            return None;
        };
        if slot.id != slot_id || slot.entry.client.is_live() {
            return None;
        }
        reg.legacy_no_mux.remove(&key);
        reg.promote.remove(&key);
        reg.promoting.remove(&key);
        reg.live.remove(&key).map(|slot| slot.entry)
    };
    removed.map(|entry| {
        entry.client.mark_dead();
        // A stream that moved off the direct route says nothing about that route.
        entry.current_via().direct_epoch
    })
}

/// Evicts `(host_id, generation)` ONLY if its current registry slot is still `slot_id` and that
/// mux is already dead. Returns `Some(direct_epoch)` only when this call evicted that exact dead
/// slot, preventing a stale request from tearing down a newer direct route epoch.
pub fn evict_dead_slot(
    lane: MuxLane,
    host_id: &str,
    generation: u64,
    slot_id: u64,
) -> Option<Option<u64>> {
    evict_dead_slot_in(lane.registry(), host_id, generation, slot_id)
}

fn evict_direct_for_host_in(registry: &Mutex<Registry>, host_id: &str) {
    let removed: Vec<MuxEntry> = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        let keys: Vec<MuxKey> = reg
            .live
            .iter()
            .filter(|(k, slot)| {
                k.host_id == host_id && slot.entry.current_path() == AttachPath::Direct
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &keys {
            reg.promote.remove(k);
            reg.promoting.remove(k);
        }
        // A resumable mux stays: its stream moves to another route instead of ending.
        keys.into_iter()
            .filter(|k| {
                !reg.live
                    .get(k)
                    .is_some_and(|slot| slot.entry.client.request_replacement())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|k| reg.live.remove(&k).map(|slot| slot.entry))
            .collect()
    };
    for entry in removed {
        entry.client.mark_dead();
    }
}

/// Takes any live `AttachPath::Direct` mux for `host_id` off its QUIC direct route when that drops
/// (a resumable one is told to reattach, another is evicted), leaving `Relay` and `SshForward`
/// muxes untouched.
pub fn evict_direct_for_host(host_id: &str) {
    for lane in MuxLane::ALL {
        evict_direct_for_host_in(lane.registry(), host_id);
    }
}

fn clear_promote_backoff_for_in(registry: &Mutex<Registry>, host_id: &str, now: Instant) {
    let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
    for (key, state) in reg.promote.iter_mut() {
        if key.host_id == host_id {
            state.failures = 0;
            state.next_promote_at = now;
        }
    }
    let live_non_direct: Vec<MuxKey> = reg
        .live
        .iter()
        .filter(|(k, slot)| {
            k.host_id == host_id
                && slot.entry.current_path() != AttachPath::Direct
                && slot.entry.client.is_live()
        })
        .map(|(k, _)| k.clone())
        .collect();
    for key in live_non_direct {
        reg.promote.insert(
            key,
            PromoteState {
                next_promote_at: now,
                failures: 0,
            },
        );
    }
}

/// Clears promotion cooldown for `host_id` (and seeds an immediate retry window for any live
/// `Relay`/`SshForward` mux on `host_id`) when a verified QUIC `Direct` route is published.
pub fn clear_promote_backoff_for(host_id: &str) {
    for lane in MuxLane::ALL {
        clear_promote_backoff_for_in(lane.registry(), host_id, Instant::now());
    }
}

fn clear_promote_backoff_all_in(registry: &Mutex<Registry>, now: Instant) {
    let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
    for state in reg.promote.values_mut() {
        state.failures = 0;
        state.next_promote_at = now;
    }
}

/// Resets Relay mux promotion backoff for every live host so a network change can immediately
/// retry promoting off `AttachPath::Relay` instead of waiting out the previous backoff window.
pub fn clear_promote_backoff_all() {
    for lane in MuxLane::ALL {
        clear_promote_backoff_all_in(lane.registry(), Instant::now());
    }
}

fn probe_live_muxes_now_in(registry: &Mutex<Registry>) {
    let clients: Vec<Arc<RelayMuxClient>> = {
        let reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.live
            .values()
            .filter(|slot| slot.entry.client.is_live())
            .map(|slot| Arc::clone(&slot.entry.client))
            .collect()
    };
    for client in clients {
        client.probe_liveness_now();
    }
}

/// Immediately sends a Ping probe on every live shared mux so a half-open socket bound to an old
/// local IP after a network switch is detected and evicted within the short reprobe grace instead
/// of waiting out the full silence limit.
pub fn probe_live_muxes_now() {
    for lane in MuxLane::ALL {
        probe_live_muxes_now_in(lane.registry());
    }
}

fn probe_slot_liveness_in(
    registry: &Mutex<Registry>,
    host_id: &str,
    generation: u64,
    slot_id: u64,
) -> bool {
    let key = MuxKey {
        host_id: host_id.to_owned(),
        generation,
    };
    let client = {
        let reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.live
            .get(&key)
            .filter(|slot| slot.id == slot_id && slot.entry.client.is_live())
            .map(|slot| Arc::clone(&slot.entry.client))
    };
    if let Some(client) = client {
        client.probe_liveness_now();
        true
    } else {
        false
    }
}

/// Immediately sends a Ping probe on `(host_id, generation)` only if its live registry slot is
/// still `slot_id`, allowing callers whose stream was moved into a protocol upgrader (such as a
/// WebSocket handshake) to trigger fast reprobe eviction without touching a newer slot.
pub fn probe_slot_liveness(lane: MuxLane, host_id: &str, generation: u64, slot_id: u64) -> bool {
    probe_slot_liveness_in(lane.registry(), host_id, generation, slot_id)
}

pub enum OpenChannelOutcome {
    Stream {
        stream: RelayMuxStream,
        path: AttachPath,
        slot_id: u64,
        reused: bool,
    },
    UseLegacy,
}

pub async fn open_channel_with<F, Fut>(
    key: MuxKey,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    open_channel_in(&GLOBAL_RELAY_MUXES, key, mux_enabled(), dial).await
}

/// [`open_channel_with`] on the mux of `lane`, dialed on its first use. The shared single-flight
/// dial runs in a detached task, so one caller timing out or cancelling its wait never aborts it
/// for concurrent waiters or later requests.
pub async fn open_lane_channel_with<F, Fut>(
    lane: MuxLane,
    key: MuxKey,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<
            Output = Result<
                (Arc<RelayMuxClient>, DialedVia),
                Result<MuxHandshakeError, ClientError>,
            >,
        > + Send
        + 'static,
{
    open_channel_detached_in(RegistryRef::Global(lane), key, mux_enabled(), None, dial).await
}

/// Lets go of `key`'s mux once it has had no channel for [`BULK_IDLE_LIMIT`], which closes its
/// connection. Ends with the mux's registry entry.
async fn close_when_idle(registry: &Mutex<Registry>, key: MuxKey) {
    loop {
        tokio::time::sleep(BULK_IDLE_CHECK).await;
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = reg.live.get(&key) else {
            return;
        };
        if slot
            .entry
            .client
            .idle_for()
            .is_some_and(|idle| idle >= BULK_IDLE_LIMIT)
        {
            reg.promote.remove(&key);
            reg.promoting.remove(&key);
            reg.live.remove(&key);
            return;
        }
    }
}

enum OpenAction {
    Done(OpenChannelOutcome),
    /// The live mux is between attachments; a channel opened now would be queued, and its
    /// request delivered even after the caller gave up.
    Reattach(Arc<RelayMuxClient>),
    Wait(watch::Receiver<Option<DialOutcome>>),
    Dial(
        watch::Sender<Option<DialOutcome>>,
        watch::Receiver<Option<DialOutcome>>,
    ),
}

fn prepare_open_action(reg: &mut Registry, key: &MuxKey, now: Instant) -> OpenAction {
    let replaced = &mut reg.replaced;
    reg.live.retain(|k, slot| {
        if k.host_id != key.host_id {
            return true;
        }
        if k.generation != key.generation || !slot.entry.client.is_live() {
            return false;
        }
        let current = slot.entry.is_current(&k.host_id);
        if !current {
            // Streams that are open on a tunnel to a former home keep it until they end, but an
            // eviction of the host still has to reach them.
            replaced.retain(|(_, mux)| mux.strong_count() > 0);
            replaced.push((k.clone(), Arc::downgrade(&slot.entry.client)));
        }
        current
    });
    if !reg.promote.is_empty() {
        let live = &reg.live;
        reg.promote.retain(|k, _| {
            live.get(k).is_some_and(|slot| {
                slot.entry.current_path() != AttachPath::Direct && slot.entry.client.is_live()
            })
        });
    }
    if !reg.promoting.is_empty() {
        let live = &reg.live;
        reg.promoting.retain(|k, in_flight| {
            live.get(k).is_some_and(|slot| {
                slot.id == in_flight.base_slot_id
                    && if in_flight.direct_only {
                        slot.entry.current_path() != AttachPath::Direct
                    } else {
                        slot.entry.current_path() == AttachPath::Relay
                    }
            })
        });
    }
    reg.legacy_no_mux.retain(|k, pin| {
        (k.host_id != key.host_id || k.generation == key.generation) && pin.holds(now)
    });

    let detached = reg
        .live
        .get(key)
        .filter(|slot| slot.entry.client.is_detached())
        .map(|slot| Arc::clone(&slot.entry.client));
    if reg.legacy_no_mux.contains_key(key) {
        OpenAction::Done(OpenChannelOutcome::UseLegacy)
    } else if let Some(client) = detached {
        OpenAction::Reattach(client)
    } else if let Some(stream) = reg.live.get(key).and_then(|slot| {
        slot.entry
            .client
            .open_stream()
            .ok()
            .map(|stream| OpenChannelOutcome::Stream {
                stream,
                path: slot.entry.current_path(),
                slot_id: slot.id,
                reused: true,
            })
    }) {
        OpenAction::Done(stream)
    } else {
        reg.live.remove(key);
        reg.promote.remove(key);
        reg.promoting.remove(key);
        if let Some(rx) = reg.dialing.get(key) {
            OpenAction::Wait(rx.clone())
        } else {
            let (tx, rx) = watch::channel(None);
            let wait_rx = rx.clone();
            reg.dialing.insert(key.clone(), rx);
            OpenAction::Dial(tx, wait_rx)
        }
    }
}

async fn open_channel_detached_in<F, Fut>(
    registry: RegistryRef,
    key: MuxKey,
    enabled: bool,
    now_override: Option<Instant>,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<
            Output = Result<
                (Arc<RelayMuxClient>, DialedVia),
                Result<MuxHandshakeError, ClientError>,
            >,
        > + Send
        + 'static,
{
    if !enabled {
        return Ok(OpenChannelOutcome::UseLegacy);
    }

    loop {
        let action = {
            let mut guard = registry.lock();
            let now = now_override.unwrap_or_else(Instant::now);
            prepare_open_action(&mut guard, &key, now)
        };

        match action {
            OpenAction::Done(outcome) => return Ok(outcome),
            OpenAction::Reattach(client) => client.wait_attached().await,
            OpenAction::Dial(tx, mut wait_rx) => {
                tokio::spawn(async move {
                    let _ =
                        run_dial_owned(registry.clone(), key.clone(), tx, now_override, dial).await;
                    if let RegistryRef::Global(lane @ MuxLane::Bulk) = registry {
                        close_when_idle(lane.registry(), key).await;
                    }
                });
                let _ = wait_rx.wait_for(|v| v.is_some()).await;
                let outcome = wait_rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
                return finish_dial_outcome(outcome);
            }
            OpenAction::Wait(mut rx) => {
                let _ = rx.wait_for(|v| v.is_some()).await;
                let outcome = rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
                return finish_dial_outcome(outcome);
            }
        }
    }
}

async fn open_channel_in<F, Fut>(
    registry: &Mutex<Registry>,
    key: MuxKey,
    enabled: bool,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    open_channel_in_inner(registry, key, enabled, None, dial).await
}

#[cfg(test)]
async fn open_channel_in_at<F, Fut>(
    registry: &Mutex<Registry>,
    key: MuxKey,
    enabled: bool,
    now: Instant,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    open_channel_in_inner(registry, key, enabled, Some(now), dial).await
}

async fn open_channel_in_inner<F, Fut>(
    registry: &Mutex<Registry>,
    key: MuxKey,
    enabled: bool,
    now_override: Option<Instant>,
    dial: F,
) -> Result<OpenChannelOutcome, ClientError>
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    if !enabled {
        return Ok(OpenChannelOutcome::UseLegacy);
    }

    loop {
        let action = {
            let mut guard = registry.lock().unwrap_or_else(|p| p.into_inner());
            let now = now_override.unwrap_or_else(Instant::now);
            prepare_open_action(&mut guard, &key, now)
        };

        match action {
            OpenAction::Done(outcome) => return Ok(outcome),
            OpenAction::Reattach(client) => client.wait_attached().await,
            OpenAction::Dial(tx, _wait_rx) => {
                let outcome = run_dial(registry, &key, tx, now_override, dial).await;
                return finish_dial_outcome(outcome);
            }
            OpenAction::Wait(mut rx) => {
                let _ = rx.wait_for(|v| v.is_some()).await;
                let outcome = rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
                return finish_dial_outcome(outcome);
            }
        }
    }
}

struct DialCleanup<'a> {
    registry: &'a Mutex<Registry>,
    key: MuxKey,
    tx: Option<watch::Sender<Option<DialOutcome>>>,
}

impl Drop for DialCleanup<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .dialing
                .remove(&self.key);
            let _ = tx.send(Some(DialOutcome::Failed(ClientError::local(
                "HOST_UNAVAILABLE",
            ))));
        }
    }
}

struct DialCleanupOwned {
    registry: RegistryRef,
    key: MuxKey,
    tx: Option<watch::Sender<Option<DialOutcome>>>,
}

impl Drop for DialCleanupOwned {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.registry.lock().dialing.remove(&self.key);
            let _ = tx.send(Some(DialOutcome::Failed(ClientError::local(
                "HOST_UNAVAILABLE",
            ))));
        }
    }
}

fn settle_dial_outcome(
    reg: &mut Registry,
    key: &MuxKey,
    settled_at: Instant,
    result: Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
) -> DialOutcome {
    match result {
        Ok((client, via)) => {
            let entry = MuxEntry {
                client,
                path: via.path,
                home: via.home,
                direct_epoch: via.direct_epoch,
            };
            let slot_id = reg.alloc_slot_id();
            reg.live.insert(
                key.clone(),
                LiveSlot {
                    entry: entry.clone(),
                    id: slot_id,
                    _local_route: super::local_route::subscribe(),
                },
            );
            reg.dialing.remove(key);
            reg.promoting.remove(key);
            if entry.path == AttachPath::Relay {
                reg.promote.insert(
                    key.clone(),
                    PromoteState {
                        next_promote_at: settled_at + promote_backoff(0),
                        failures: 0,
                    },
                );
            } else {
                reg.promote.remove(key);
            }
            DialOutcome::Ready(entry, slot_id)
        }
        Err(Ok(MuxHandshakeError::Unsupported)) => {
            reg.legacy_no_mux
                .insert(key.clone(), LegacyPin::Unsupported);
            reg.dialing.remove(key);
            reg.promote.remove(key);
            reg.promoting.remove(key);
            DialOutcome::Unsupported
        }
        Err(Ok(MuxHandshakeError::Transport(error))) => {
            // A transport failure proves nothing about whether the daemon can multiplex: the
            // stream can break during the handshake on a host that would otherwise serve mux.
            // The legacy per-stream tunnel is known to work, so serve this request over it
            // instead of failing, and remember the host for a while so later requests skip the
            // doomed dial. The memory expires after `TRANSIENT_LEGACY_PIN`; `evict_host`, a
            // generation change and `evict_generation` clear it sooner.
            tracing::warn!(
                host_id = %key.host_id,
                generation = key.generation,
                error = %error,
                "relay mux handshake failed; falling back to the legacy per-stream tunnel"
            );
            reg.legacy_no_mux.insert(
                key.clone(),
                LegacyPin::Until(settled_at + TRANSIENT_LEGACY_PIN),
            );
            reg.dialing.remove(key);
            reg.promote.remove(key);
            reg.promoting.remove(key);
            DialOutcome::Unsupported
        }
        Err(Err(client_err)) => {
            reg.dialing.remove(key);
            reg.promote.remove(key);
            reg.promoting.remove(key);
            DialOutcome::Failed(client_err)
        }
    }
}

async fn run_dial<F, Fut>(
    registry: &Mutex<Registry>,
    key: &MuxKey,
    tx: watch::Sender<Option<DialOutcome>>,
    now_override: Option<Instant>,
    dial: F,
) -> DialOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    let mut cleanup = DialCleanup {
        registry,
        key: key.clone(),
        tx: Some(tx),
    };
    let result = dial().await;
    let settled_at = now_override.unwrap_or_else(Instant::now);
    let outcome = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        settle_dial_outcome(&mut reg, key, settled_at, result)
    };
    if let Some(tx) = cleanup.tx.take() {
        let _ = tx.send(Some(outcome.clone()));
    }
    outcome
}

async fn run_dial_owned<F, Fut>(
    registry: RegistryRef,
    key: MuxKey,
    tx: watch::Sender<Option<DialOutcome>>,
    now_override: Option<Instant>,
    dial: F,
) -> DialOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>>,
    >,
{
    let mut cleanup = DialCleanupOwned {
        registry: registry.clone(),
        key: key.clone(),
        tx: Some(tx),
    };
    let result = dial().await;
    let settled_at = now_override.unwrap_or_else(Instant::now);
    let outcome = {
        let mut reg = registry.lock();
        settle_dial_outcome(&mut reg, &key, settled_at, result)
    };
    if let Some(tx) = cleanup.tx.take() {
        let _ = tx.send(Some(outcome.clone()));
    }
    outcome
}

fn finish_dial_outcome(outcome: DialOutcome) -> Result<OpenChannelOutcome, ClientError> {
    match outcome {
        DialOutcome::Ready(entry, slot_id) => entry
            .client
            .open_stream()
            .map(|stream| OpenChannelOutcome::Stream {
                stream,
                path: entry.current_path(),
                slot_id,
                reused: false,
            })
            .map_err(|error| {
                tracing::warn!(
                    path = ?entry.current_path(),
                    cause = %error,
                    "relay mux channel open failed; the caller will fall back to a legacy tunnel"
                );
                ClientError::local("HOST_UNAVAILABLE")
            }),
        DialOutcome::Unsupported => Ok(OpenChannelOutcome::UseLegacy),
        DialOutcome::Failed(err) => Err(err),
    }
}

pub async fn handshake_stream<S>(
    secure: ferryx_attach_core::crypto::SecureStream<S>,
) -> Result<Arc<RelayMuxClient>, MuxHandshakeError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    RelayMuxClient::handshake(secure, RELAY_MUX_PING_INTERVAL, RELAY_MUX_SILENCE_LIMIT).await
}

fn resume_skipped(key: &MuxKey) -> bool {
    let now = tokio::time::Instant::now();
    let mut reg = GLOBAL_RELAY_MUXES.lock().unwrap_or_else(|p| p.into_inner());
    reg.no_resume.retain(|_, until| now < *until);
    reg.no_resume.contains_key(key)
}

pub fn skip_resume(key: &MuxKey) {
    GLOBAL_RELAY_MUXES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .no_resume
        .insert(key.clone(), tokio::time::Instant::now() + RESUME_SKIP);
}

/// A host's mux on a session from `dialer`. With `resume` it is resumable (`FXMUX2`) and
/// kept attached by `dialer`; a host that refuses that costs one more session, is dialed with
/// `FXMUX1`, and is not offered `FXMUX2` again for [`RESUME_SKIP`] (D10), unless it was only at its stream limit.
pub async fn dial_mux<D: Redial>(
    key: &MuxKey,
    dialer: Arc<D>,
    resume: bool,
    deadline: tokio::time::Instant,
) -> Result<(Arc<RelayMuxClient>, DialedVia), Result<MuxHandshakeError, ClientError>> {
    let (mut secure, mut via) = dialer.establish(deadline).await.map_err(Err)?;
    if resume && !resume_skipped(key) {
        let open = resume_link::open(
            secure,
            via.clone(),
            Arc::clone(&dialer),
            key.host_id.clone(),
        );
        let opened = tokio::time::timeout_at(deadline, open)
            .await
            .map_err(|_| Err(ClientError::local("TIMEOUT")))?;
        match opened {
            Ok(mux) => return Ok((mux, via)),
            Err(OpenError::Transport(error)) => {
                return Err(Ok(MuxHandshakeError::Transport(error)))
            }
            Err(OpenError::Refused(reply)) => {
                tracing::info!(
                    host_id = %key.host_id,
                    ?reply,
                    "paired host refused a resumable mux; using a plain one"
                );
                // A host at its stream limit has room again as soon as one ends.
                if reply != ResumeReply::Denied(ResumeDenial::Limit) {
                    skip_resume(key);
                }
                (secure, via) = dialer.establish(deadline).await.map_err(Err)?;
            }
        }
    }
    let mux = tokio::time::timeout_at(deadline, handshake_stream(secure))
        .await
        .map_err(|_| Err(ClientError::local("TIMEOUT")))?
        .map_err(Ok)?;
    Ok((mux, via))
}

#[cfg(test)]
#[path = "relay_mux_tests.rs"]
mod tests;
