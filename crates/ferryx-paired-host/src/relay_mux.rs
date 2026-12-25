//! Per-host client registry for multiplexed Noise-encrypted gateway tunnels (`FXMUX1`).
//!
//! One live [`RelayMuxClient`] per `(host_id, generation)` carries every paired HTTP request,
//! terminal WebSocket, and DAG watch over a single encrypted session. Concurrent callers
//! coalesce onto one dial; an older daemon that answers HTTP 400 to `FXMUX1` is remembered per
//! `(host_id, generation)` and falls back to the legacy one-session-per-stream path.

use super::path_select::AttachPath;
use crate::client_error::ClientError;
use ferryx_remote_core::home_relay::HomeRelay;
use ferryx_remote_core::relay_mux::{
    MuxHandshakeError, RelayMuxClient, RelayMuxStream, RELAY_MUX_PING_INTERVAL,
    RELAY_MUX_SILENCE_LIMIT,
};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Whether a relay session dialed to `home` (`None` is the canonical relay) may still take new
/// requests to `host_id`.
pub type HomeCurrency = fn(&str, Option<&HomeRelay>) -> bool;

static HOME_CURRENCY: OnceLock<HomeCurrency> = OnceLock::new();

/// Installed by the owner of the saved home routes before it first records one. Until then no
/// home is known, so only a canonical session is current.
pub fn set_home_currency(currency: HomeCurrency) {
    let _ = HOME_CURRENCY.set(currency);
}

/// How a session was dialed: its path, the home node it used, and a direct path's epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialedVia {
    pub path: AttachPath,
    pub home: Option<HomeRelay>,
    pub direct_epoch: Option<u64>,
}

impl From<AttachPath> for DialedVia {
    fn from(path: AttachPath) -> Self {
        Self {
            path,
            home: None,
            direct_epoch: None,
        }
    }
}

impl DialedVia {
    /// Whether a new request may still use the session. A direct path outlives a relay move.
    pub fn is_current(&self, host_id: &str) -> bool {
        self.path != AttachPath::Relay
            || HOME_CURRENCY.get().map_or(self.home.is_none(), |currency| {
                currency(host_id, self.home.as_ref())
            })
    }
}

/// How long a transport failure during the mux handshake keeps a generation on the legacy
/// tunnel before the mux is dialed again.
const TRANSIENT_LEGACY_PIN: Duration = Duration::from_secs(60);

/// Initial cooldown after a `Relay` mux is established before trying to promote to a faster path.
pub const RELAY_PROMOTE_BASE: Duration = Duration::from_secs(30);
/// Upper bound on the exponential backoff between failed promotion attempts.
pub const RELAY_PROMOTE_MAX: Duration = Duration::from_secs(300);

/// Cooldown before the next promotion attempt (`30s, 60s, 120s, 240s, 300s`).
pub fn promote_backoff(failures: u32) -> Duration {
    let shift = failures.min(4);
    (RELAY_PROMOTE_BASE * (1u32 << shift)).min(RELAY_PROMOTE_MAX)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MuxKey {
    pub host_id: String,
    pub generation: u64,
}

#[derive(Clone)]
pub struct MuxEntry {
    pub client: Arc<RelayMuxClient>,
    pub path: AttachPath,
    /// The home node a `Relay` tunnel was dialed on; `None` for the canonical relay.
    pub home: Option<HomeRelay>,
    pub direct_epoch: Option<u64>,
}

impl MuxEntry {
    /// Whether a relay tunnel still ends at the origin and epoch its host is dialed on now.
    fn is_current(&self, host_id: &str) -> bool {
        DialedVia {
            path: self.path,
            home: self.home.clone(),
            direct_epoch: self.direct_epoch,
        }
        .is_current(host_id)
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
}

#[derive(Clone)]
enum RegistryRef {
    Global,
    #[cfg(test)]
    Local(Arc<Mutex<Registry>>),
}

impl RegistryRef {
    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        match self {
            Self::Global => GLOBAL_RELAY_MUXES.lock().unwrap_or_else(|p| p.into_inner()),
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
                        slot.entry.path != AttachPath::Direct
                    } else {
                        slot.entry.path == AttachPath::Relay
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
                        },
                    );
                    reg.promote.remove(&self.key);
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
                            slot.entry.path != AttachPath::Direct
                        } else {
                            slot.entry.path == AttachPath::Relay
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
        .map(|(_, slot)| slot.entry.path)
}

/// True when `host_id` currently has a live `FXMUX1` client backed by `AttachPath::Direct`.
pub fn is_direct_live(host_id: &str) -> bool {
    active_path(host_id) == Some(AttachPath::Direct)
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
pub fn begin_or_wait_direct_promotion(key: &MuxKey) -> DirectPromotionAction {
    begin_or_wait_direct_promotion_at(RegistryRef::Global, key, Instant::now())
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
    if slot.entry.path == AttachPath::Direct {
        return DirectPromotionAction::AlreadyDirect;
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
pub fn try_begin_promotion(key: &MuxKey) -> Option<PromotePermit> {
    try_begin_promotion_at(RegistryRef::Global, key, Instant::now())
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
        if slot.entry.path != AttachPath::Relay || !slot.entry.client.is_live() {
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
    let removed: Vec<MuxEntry> = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        reg.legacy_no_mux.retain(|k, _| k.host_id != host_id);
        reg.promote.retain(|k, _| k.host_id != host_id);
        reg.promoting.retain(|k, _| k.host_id != host_id);
        let keys: Vec<MuxKey> = reg
            .live
            .keys()
            .filter(|k| k.host_id == host_id)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| reg.live.remove(&k).map(|slot| slot.entry))
            .collect()
    };
    for entry in removed {
        entry.client.mark_dead();
    }
}

pub fn evict_host(host_id: &str) {
    evict_host_in(&GLOBAL_RELAY_MUXES, host_id);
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
        reg.promote.remove(&key);
        reg.promoting.remove(&key);
        reg.live.remove(&key).map(|slot| slot.entry)
    };
    if let Some(entry) = removed {
        entry.client.mark_dead();
    }
}

pub fn evict_generation(host_id: &str, generation: u64) {
    evict_generation_in(&GLOBAL_RELAY_MUXES, host_id, generation);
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
pub fn evict_generation_if_dead(host_id: &str, generation: u64) -> bool {
    evict_generation_if_dead_in(&GLOBAL_RELAY_MUXES, host_id, generation)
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
        entry.direct_epoch
    })
}

/// Evicts `(host_id, generation)` ONLY if its current registry slot is still `slot_id` and that
/// mux is already dead. Returns `Some(direct_epoch)` only when this call evicted that exact dead
/// slot, preventing a stale request from tearing down a newer direct route epoch.
pub fn evict_dead_slot(host_id: &str, generation: u64, slot_id: u64) -> Option<Option<u64>> {
    evict_dead_slot_in(&GLOBAL_RELAY_MUXES, host_id, generation, slot_id)
}

fn evict_direct_for_host_in(registry: &Mutex<Registry>, host_id: &str) {
    let removed: Vec<MuxEntry> = {
        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
        let keys: Vec<MuxKey> = reg
            .live
            .iter()
            .filter(|(k, slot)| k.host_id == host_id && slot.entry.path == AttachPath::Direct)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &keys {
            reg.promote.remove(k);
            reg.promoting.remove(k);
        }
        keys.into_iter()
            .filter_map(|k| reg.live.remove(&k).map(|slot| slot.entry))
            .collect()
    };
    for entry in removed {
        entry.client.mark_dead();
    }
}

/// Evicts any live `AttachPath::Direct` mux for `host_id` when its QUIC direct route drops,
/// leaving `Relay` and `SshForward` muxes untouched.
pub fn evict_direct_for_host(host_id: &str) {
    evict_direct_for_host_in(&GLOBAL_RELAY_MUXES, host_id);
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
                && slot.entry.path != AttachPath::Direct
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
    clear_promote_backoff_for_in(&GLOBAL_RELAY_MUXES, host_id, Instant::now());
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
    clear_promote_backoff_all_in(&GLOBAL_RELAY_MUXES, Instant::now());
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
    probe_live_muxes_now_in(&GLOBAL_RELAY_MUXES);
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
pub fn probe_slot_liveness(host_id: &str, generation: u64, slot_id: u64) -> bool {
    probe_slot_liveness_in(&GLOBAL_RELAY_MUXES, host_id, generation, slot_id)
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

/// Like [`open_channel_with`], but executes the shared single-flight dial in a detached task
/// so one caller timing out or cancelling its wait never aborts the in-flight dial for concurrent
/// waiters or subsequent requests.
pub async fn open_channel_detached_with<F, Fut>(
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
    open_channel_detached_in(RegistryRef::Global, key, mux_enabled(), None, dial).await
}

enum OpenAction {
    Done(OpenChannelOutcome),
    Wait(watch::Receiver<Option<DialOutcome>>),
    Dial(
        watch::Sender<Option<DialOutcome>>,
        watch::Receiver<Option<DialOutcome>>,
    ),
}

fn prepare_open_action(reg: &mut Registry, key: &MuxKey, now: Instant) -> OpenAction {
    reg.live.retain(|k, slot| {
        k.host_id != key.host_id
            || (k.generation == key.generation
                && slot.entry.client.is_live()
                // Streams that are open on a tunnel to a former home keep it until they end.
                && slot.entry.is_current(&k.host_id))
    });
    if !reg.promote.is_empty() {
        let live = &reg.live;
        reg.promote.retain(|k, _| {
            live.get(k).is_some_and(|slot| {
                slot.entry.path != AttachPath::Direct && slot.entry.client.is_live()
            })
        });
    }
    if !reg.promoting.is_empty() {
        let live = &reg.live;
        reg.promoting.retain(|k, in_flight| {
            live.get(k).is_some_and(|slot| {
                slot.id == in_flight.base_slot_id
                    && if in_flight.direct_only {
                        slot.entry.path != AttachPath::Direct
                    } else {
                        slot.entry.path == AttachPath::Relay
                    }
            })
        });
    }
    reg.legacy_no_mux.retain(|k, pin| {
        (k.host_id != key.host_id || k.generation == key.generation) && pin.holds(now)
    });

    if reg.legacy_no_mux.contains_key(key) {
        OpenAction::Done(OpenChannelOutcome::UseLegacy)
    } else if let Some(stream) = reg.live.get(key).and_then(|slot| {
        slot.entry
            .client
            .open_stream()
            .ok()
            .map(|stream| OpenChannelOutcome::Stream {
                stream,
                path: slot.entry.path,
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

    let action = {
        let mut guard = registry.lock();
        let now = now_override.unwrap_or_else(Instant::now);
        prepare_open_action(&mut guard, &key, now)
    };

    match action {
        OpenAction::Done(outcome) => Ok(outcome),
        OpenAction::Dial(tx, mut wait_rx) => {
            let dial_registry = registry.clone();
            let dial_key = key.clone();
            tokio::spawn(async move {
                let _ = run_dial_owned(dial_registry, dial_key, tx, now_override, dial).await;
            });
            let _ = wait_rx.wait_for(|v| v.is_some()).await;
            let outcome = wait_rx
                .borrow()
                .clone()
                .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
            finish_dial_outcome(outcome)
        }
        OpenAction::Wait(mut rx) => {
            let _ = rx.wait_for(|v| v.is_some()).await;
            let outcome = rx
                .borrow()
                .clone()
                .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
            finish_dial_outcome(outcome)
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

    let action = {
        let mut guard = registry.lock().unwrap_or_else(|p| p.into_inner());
        let now = now_override.unwrap_or_else(Instant::now);
        prepare_open_action(&mut guard, &key, now)
    };

    match action {
        OpenAction::Done(outcome) => Ok(outcome),
        OpenAction::Dial(tx, _wait_rx) => {
            let outcome = run_dial(registry, &key, tx, now_override, dial).await;
            finish_dial_outcome(outcome)
        }
        OpenAction::Wait(mut rx) => {
            let _ = rx.wait_for(|v| v.is_some()).await;
            let outcome = rx
                .borrow()
                .clone()
                .unwrap_or_else(|| DialOutcome::Failed(ClientError::local("HOST_UNAVAILABLE")));
            finish_dial_outcome(outcome)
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
                path: entry.path,
                slot_id,
                reused: false,
            })
            .map_err(|error| {
                tracing::warn!(
                    path = ?entry.path,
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

#[cfg(test)]
#[path = "relay_mux_tests.rs"]
pub(super) mod tests;
