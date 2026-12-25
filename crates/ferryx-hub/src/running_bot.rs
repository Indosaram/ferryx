//! The bot whose hub runs in this process, and the process-wide state that belongs to it.
//!
//! A daemon can switch hosted bots without a restart or run multiple bots concurrently in separate
//! [`BotScope`] handles. State that belongs to one bot opening (its settings, stores, sessions,
//! approvals) lives in a [`BotSlot`], keyed by the monotonic opening id so concurrent scopes
//! never overwrite one another and an ended opening can be evicted cleanly. State of the machine
//! (executable paths, machine id, sockets) stays a plain static.
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, Weak};

use crate::supervisor_home::SupervisorId;

/// A non-default bot and the entries of its own env file.
type OwnEnv = (SupervisorId, Arc<BTreeMap<String, String>>);

trait EvictableSlot: Send + Sync {
    fn evict(&self, opening: u64);
}

static REGISTERED_SLOTS: LazyLock<Mutex<Vec<Weak<dyn EvictableSlot>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn register_slot(slot: Weak<dyn EvictableSlot>) {
    let mut reg = REGISTERED_SLOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reg.retain(|existing| existing.strong_count() > 0);
    reg.push(slot);
}

fn evict_opening_globally(opening: u64) {
    let slots: Vec<Arc<dyn EvictableSlot>> = {
        let mut reg = REGISTERED_SLOTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut live = Vec::with_capacity(reg.len());
        reg.retain(|weak| match weak.upgrade() {
            Some(arc) => {
                live.push(arc);
                true
            }
            None => false,
        });
        live
    };
    for slot in slots {
        slot.evict(opening);
    }
}

/// Ref-counted lifetime handle for one bot opening. When `RUNNING`, every [`BotScope`], and every
/// carried task referencing this opening have dropped, all [`BotSlot`] entries for `id` are
/// evicted automatically.
#[derive(Debug)]
struct OpeningHandle {
    id: u64,
}

impl Drop for OpeningHandle {
    fn drop(&mut self) {
        evict_opening_globally(self.id);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RunningBot {
    /// Which opening of a bot's hub this is; monotonically allocated across switches and scopes.
    opening: u64,
    /// Keeps `opening` alive across `RUNNING`, [`BotScope`]s, and carried tasks; dropping the last
    /// clone evicts every [`BotSlot`] entry for `opening`.
    _lease: Arc<OpeningHandle>,
    /// `None` for the `default` bot.
    pub(crate) own: Option<OwnEnv>,
}

static NEXT_OPENING: AtomicU64 = AtomicU64::new(1);

fn allocate_opening() -> (u64, Arc<OpeningHandle>) {
    let id = NEXT_OPENING.fetch_add(1, Ordering::Relaxed);
    (id, Arc::new(OpeningHandle { id }))
}

static RUNNING: LazyLock<RwLock<RunningBot>> = LazyLock::new(|| {
    RwLock::new(RunningBot {
        opening: 0,
        _lease: Arc::new(OpeningHandle { id: 0 }),
        own: None,
    })
});

tokio::task_local! {
    static CARRIED: RunningBot;
}

/// An explicit per-bot execution scope allowing multiple bots to run concurrently in the same
/// process with isolated [`BotSlot`] entries and per-bot `hub_env` views.
#[derive(Debug, Clone)]
pub struct BotScope(RunningBot);

impl BotScope {
    /// Captures the caller's currently active bot scope (either a carried [`BotScope`] or the
    /// process-wide running bot) without allocating a new opening.
    pub fn current() -> Self {
        Self(current())
    }

    /// Allocates a fresh monotonic opening for `id` (loading `~/.ferryx/hubs/<id>/env` for
    /// non-default bots when `env` is `None`).
    pub fn open(id: SupervisorId, env: Option<Arc<BTreeMap<String, String>>>) -> Self {
        let own = (!id.is_default()).then(|| {
            let entries = env.unwrap_or_else(|| Arc::new(crate::hub_env::read_file_env_for(&id)));
            (id, entries)
        });
        let (opening, lease) = allocate_opening();
        Self(RunningBot {
            opening,
            _lease: lease,
            own,
        })
    }

    /// The unique monotonic opening id of this scope.
    pub fn opening(&self) -> u64 {
        self.0.opening
    }

    /// The supervisor bot id associated with this scope.
    pub fn bot_id(&self) -> SupervisorId {
        self.0
            .own
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_default()
    }

    /// Runs `future` inside this bot scope.
    pub fn scope<F: std::future::Future>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        CARRIED.scope(self.0.clone(), future)
    }

    /// Runs synchronous `work` inside this bot scope.
    pub fn scope_sync<R>(&self, work: impl FnOnce() -> R) -> R {
        CARRIED.sync_scope(self.0.clone(), work)
    }

    /// Spawns `future` on the Tokio runtime carrying this bot scope.
    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.scope_sync(|| crate::running_bot::spawn(future))
    }
}

/// The bot of the calling task: the one [`carry`] or [`BotScope`] keeps for it, else the one
/// running now.
pub(crate) fn current() -> RunningBot {
    CARRIED.try_with(Clone::clone).unwrap_or_else(|_| {
        RUNNING
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    })
}

/// Makes `own` (`None`: `default`) the running bot. The bot already running keeps its state.
pub(crate) fn enter(own: Option<OwnEnv>) {
    let id = |own: &Option<OwnEnv>| own.as_ref().map(|(id, _)| id.clone());
    let old_lease = {
        let mut running = RUNNING.write().unwrap_or_else(PoisonError::into_inner);
        let replaced = if id(&running.own) != id(&own) {
            let (opening, lease) = allocate_opening();
            running.opening = opening;
            Some(std::mem::replace(&mut running._lease, lease))
        } else {
            None
        };
        running.own = own;
        replaced
    };
    drop(old_lease);
}

/// Ends the running bot: its hub closed, so every [`BotSlot`] is empty, for the same bot too.
pub fn leave() {
    let old_lease = {
        let mut running = RUNNING.write().unwrap_or_else(PoisonError::into_inner);
        let (opening, lease) = allocate_opening();
        running.opening = opening;
        running.own = None;
        std::mem::replace(&mut running._lease, lease)
    };
    drop(old_lease);
}

/// Runs `future` as the bot running now to its end, whatever bot runs later: a turn that outlives
/// its hub never reads the next bot's settings or tokens. A task it spawns carries again.
pub fn carry<F: std::future::Future>(future: F) -> impl std::future::Future<Output = F::Output> {
    CARRIED.scope(current(), future)
}

/// [`carry`] for work on the blocking pool, where a task's own bot is not seen.
pub fn carry_blocking<R>(work: impl FnOnce() -> R) -> impl FnOnce() -> R {
    let bot = current();
    move || CARRIED.sync_scope(bot, work)
}

/// Starts `future` as the running bot, which it stays to its end ([`carry`]). Every task of the hub
/// crate starts through here, or carries by hand where a `JoinSet` or a runtime handle owns it
/// (`tests/bot_spawns.rs` holds that): a task may outlive its hub, and must not read the next
/// bot's settings, tokens, workspace or [`BotSlot`]s, nor start a child with them.
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(carry(future))
}

/// [`spawn`] on the blocking pool.
pub fn spawn_blocking<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(carry_blocking(work))
}

#[derive(Debug)]
struct SlotMap<T>(Mutex<HashMap<u64, T>>);

impl<T: Send + 'static> EvictableSlot for SlotMap<T> {
    fn evict(&self, opening: u64) {
        let removed = {
            let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.remove(&opening)
        };
        drop(removed);
    }
}

/// Process-wide state scoped per active bot opening. Concurrent [`BotScope`]s hold independent
/// entries simultaneously without overwriting one another, and closed openings are evicted
/// automatically once their last [`BotScope`] and carried task finish.
#[derive(Debug)]
pub struct BotSlot<T>(Mutex<Option<Arc<SlotMap<T>>>>);

impl<T> Default for BotSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> BotSlot<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn existing_map(&self) -> Option<Arc<SlotMap<T>>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone)
    }

    fn ensure_map(&self) -> Arc<SlotMap<T>>
    where
        T: Send + 'static,
    {
        let (arc, created) = {
            let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = held.as_ref() {
                (Arc::clone(existing), false)
            } else {
                let arc = Arc::new(SlotMap(Mutex::new(HashMap::new())));
                *held = Some(Arc::clone(&arc));
                (arc, true)
            }
        };
        if created {
            let erased: Arc<dyn EvictableSlot> = Arc::clone(&arc) as Arc<dyn EvictableSlot>;
            register_slot(Arc::downgrade(&erased));
        }
        arc
    }

    pub fn set(&self, value: T)
    where
        T: Send + 'static,
    {
        let opening = current().opening;
        let map_arc = self.ensure_map();
        let replaced = {
            let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.insert(opening, value)
        };
        drop(replaced);
    }

    pub fn get(&self) -> Option<T>
    where
        T: Clone,
    {
        let opening = current().opening;
        let map_arc = self.existing_map()?;
        let map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&opening).cloned()
    }

    /// Returns the current opening's value, or stores and returns `value` if empty.
    pub fn get_or_insert(&self, value: T) -> T
    where
        T: Clone + Send + 'static,
    {
        let opening = current().opening;
        let map_arc = self.ensure_map();
        let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.entry(opening).or_insert(value).clone()
    }

    /// Empties the current opening's slot.
    pub fn clear(&self) {
        let opening = current().opening;
        let Some(map_arc) = self.existing_map() else {
            return;
        };
        let removed = {
            let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.remove(&opening)
        };
        drop(removed);
    }

    /// Empties the current opening's slot when it still holds what `mine` recognizes.
    pub fn clear_if(&self, mine: impl FnOnce(&T) -> bool) {
        let opening = current().opening;
        let Some(map_arc) = self.existing_map() else {
            return;
        };
        let removed = {
            let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
            if map.get(&opening).is_some_and(mine) {
                map.remove(&opening)
            } else {
                None
            }
        };
        drop(removed);
    }

    /// Removes the entry belonging to `opening` (for example, when a [`BotScope`] closes).
    pub fn evict_opening(&self, opening: u64) {
        let Some(map_arc) = self.existing_map() else {
            return;
        };
        let removed = {
            let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.remove(&opening)
        };
        drop(removed);
    }

    /// Runs `use_value` on the current opening's value, a new default one at first.
    pub fn with<R>(&self, use_value: impl FnOnce(&mut T) -> R) -> R
    where
        T: Default + Send + 'static,
    {
        let opening = current().opening;
        let map_arc = self.ensure_map();
        let mut map = map_arc.0.lock().unwrap_or_else(PoisonError::into_inner);
        use_value(map.entry(opening).or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_bot_scopes_isolate_bot_slot_entries_clear_if_and_evict() {
        static SLOT: BotSlot<String> = BotSlot::new();

        let default_scope = BotScope::open(SupervisorId::default(), None);
        let work_env = Arc::new(BTreeMap::from([(
            "SLACK_HOME_CHANNEL".to_owned(),
            "CWORK".to_owned(),
        )]));
        let work_scope = BotScope::open(SupervisorId::parse("work").unwrap(), Some(work_env));
        assert_ne!(default_scope.opening(), work_scope.opening());
        assert_eq!(default_scope.bot_id(), SupervisorId::default());
        assert_eq!(work_scope.bot_id().as_str(), "work");

        default_scope.scope_sync(|| {
            assert_eq!(crate::hub_env::active_bot(), SupervisorId::default());
            SLOT.set("default-val".to_owned());
        });
        work_scope.scope_sync(|| {
            assert_eq!(crate::hub_env::active_bot().as_str(), "work");
            assert_eq!(
                crate::hub_env::var("SLACK_HOME_CHANNEL").as_deref(),
                Ok("CWORK")
            );
            assert_eq!(SLOT.get(), None);
            SLOT.set("work-val".to_owned());
        });

        // Both concurrent scopes observe their own values simultaneously via spawned tasks.
        let t_default = default_scope.spawn(async { (crate::hub_env::active_bot(), SLOT.get()) });
        let t_work = work_scope.spawn(async {
            (
                crate::hub_env::active_bot(),
                SLOT.get(),
                crate::hub_env::var("SLACK_HOME_CHANNEL").ok(),
            )
        });
        let (d_id, d_val) = t_default.await.unwrap();
        let (w_id, w_val, w_chan) = t_work.await.unwrap();
        assert_eq!(d_id, SupervisorId::default());
        assert_eq!(d_val.as_deref(), Some("default-val"));
        assert_eq!(w_id.as_str(), "work");
        assert_eq!(w_val.as_deref(), Some("work-val"));
        assert_eq!(w_chan.as_deref(), Some("CWORK"));

        // `clear_if` is scoped to the current opening only.
        work_scope.scope_sync(|| {
            SLOT.clear_if(|v| v == "default-val");
            assert_eq!(SLOT.get().as_deref(), Some("work-val"));
            SLOT.clear_if(|v| v == "work-val");
            assert_eq!(SLOT.get(), None);
        });
        assert_eq!(
            default_scope.scope_sync(|| SLOT.get()).as_deref(),
            Some("default-val"),
            "clearing work_scope must not touch default_scope"
        );

        // `evict_opening` removes only the targeted opening.
        work_scope.scope_sync(|| SLOT.set("work-val-2".to_owned()));
        SLOT.evict_opening(default_scope.opening());
        assert_eq!(default_scope.scope_sync(|| SLOT.get()), None);
        assert_eq!(
            work_scope.scope_sync(|| SLOT.get()).as_deref(),
            Some("work-val-2")
        );
        SLOT.evict_opening(work_scope.opening());
        assert_eq!(work_scope.scope_sync(|| SLOT.get()), None);
    }

    #[tokio::test]
    async fn bot_slot_with_and_get_or_insert_isolate_per_scope() {
        static COUNTER: BotSlot<Vec<u32>> = BotSlot::new();
        static LABEL: BotSlot<String> = BotSlot::new();

        let s1 = BotScope::open(SupervisorId::default(), None);
        let s2 = BotScope::open(SupervisorId::parse("lab").unwrap(), None);

        s1.scope(async {
            COUNTER.with(|v| v.push(1));
            assert_eq!(LABEL.get_or_insert("first".into()), "first");
            assert_eq!(LABEL.get_or_insert("ignored".into()), "first");
        })
        .await;
        s2.scope(async {
            COUNTER.with(|v| v.push(2));
            assert_eq!(LABEL.get_or_insert("second".into()), "second");
        })
        .await;

        assert_eq!(s1.scope_sync(|| COUNTER.with(|v| v.clone())), vec![1]);
        assert_eq!(s2.scope_sync(|| COUNTER.with(|v| v.clone())), vec![2]);
        assert_eq!(s1.scope_sync(|| LABEL.get()).as_deref(), Some("first"));
        assert_eq!(s2.scope_sync(|| LABEL.get()).as_deref(), Some("second"));

        COUNTER.evict_opening(s1.opening());
        COUNTER.evict_opening(s2.opening());
        LABEL.evict_opening(s1.opening());
        LABEL.evict_opening(s2.opening());
    }

    #[tokio::test]
    async fn bot_scope_current_shares_opening_and_drop_evicts_bot_slots() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        static DROPPABLE: BotSlot<DropFlag> = BotSlot::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);

        let scope = BotScope::open(SupervisorId::parse("ephemeral").unwrap(), None);
        let captured = scope.scope_sync(|| {
            DROPPABLE.set(DropFlag(flag));
            BotScope::current()
        });
        assert_eq!(captured.opening(), scope.opening());
        assert_eq!(captured.bot_id().as_str(), "ephemeral");

        drop(scope);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "captured BotScope::current clone must keep the opening alive"
        );
        drop(captured);
        assert!(
            dropped.load(Ordering::SeqCst),
            "dropping the last reference to an opening must auto-evict all BotSlot entries"
        );
    }
}
