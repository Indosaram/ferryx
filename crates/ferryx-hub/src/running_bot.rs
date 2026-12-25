//! The bot whose hub runs in this process, and the process-wide state that belongs to it.
//!
//! A daemon can switch hosted bots without a restart or run multiple bots concurrently in separate
//! [`BotScope`] handles. State that belongs to one bot opening (its settings, stores, sessions,
//! approvals) lives in a [`BotSlot`], keyed by the monotonic opening id so concurrent scopes
//! never overwrite one another and an ended opening can be evicted cleanly. State of the machine
//! (executable paths, machine id, sockets) stays a plain static.
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::supervisor_home::SupervisorId;

/// A non-default bot and the entries of its own env file.
type OwnEnv = (SupervisorId, Arc<BTreeMap<String, String>>);

#[derive(Debug, Clone)]
pub(crate) struct RunningBot {
    /// Which opening of a bot's hub this is; monotonically allocated across switches and scopes.
    opening: u64,
    /// `None` for the `default` bot.
    pub(crate) own: Option<OwnEnv>,
}

static NEXT_OPENING: AtomicU64 = AtomicU64::new(1);

fn next_opening() -> u64 {
    NEXT_OPENING.fetch_add(1, Ordering::Relaxed)
}

static RUNNING: RwLock<RunningBot> = RwLock::new(RunningBot {
    opening: 0,
    own: None,
});

tokio::task_local! {
    static CARRIED: RunningBot;
}

/// An explicit per-bot execution scope allowing multiple bots to run concurrently in the same
/// process with isolated [`BotSlot`] entries and per-bot `hub_env` views.
#[derive(Debug, Clone)]
pub struct BotScope(RunningBot);

impl BotScope {
    /// Allocates a fresh monotonic opening for `id` (with optional env entries for non-default
    /// bots).
    pub fn open(id: SupervisorId, env: Option<Arc<BTreeMap<String, String>>>) -> Self {
        let own = (!id.is_default())
            .then(|| (id, env.unwrap_or_else(|| Arc::new(BTreeMap::new()))));
        Self(RunningBot {
            opening: next_opening(),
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
    let mut running = RUNNING.write().unwrap_or_else(PoisonError::into_inner);
    if id(&running.own) != id(&own) {
        running.opening = next_opening();
    }
    running.own = own;
}

/// Ends the running bot: its hub closed, so every [`BotSlot`] is empty, for the same bot too.
pub fn leave() {
    let mut running = RUNNING.write().unwrap_or_else(PoisonError::into_inner);
    running.opening = next_opening();
    running.own = None;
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

/// Process-wide state scoped per active bot opening. Concurrent [`BotScope`]s hold independent
/// entries simultaneously without overwriting one another, and [`BotSlot::evict_opening`] drops
/// an ended opening's entry.
#[derive(Debug)]
pub struct BotSlot<T>(Mutex<Option<HashMap<u64, T>>>);

impl<T> Default for BotSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> BotSlot<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn held(&self) -> MutexGuard<'_, Option<HashMap<u64, T>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, value: T) {
        let opening = current().opening;
        let mut held = self.held();
        held.get_or_insert_with(HashMap::new).insert(opening, value);
    }

    pub fn get(&self) -> Option<T>
    where
        T: Clone,
    {
        let opening = current().opening;
        self.held()
            .as_ref()
            .and_then(|map| map.get(&opening))
            .cloned()
    }

    /// Returns the current opening's value, or stores and returns `value` if empty.
    pub fn get_or_insert(&self, value: T) -> T
    where
        T: Clone,
    {
        let opening = current().opening;
        let mut held = self.held();
        held.get_or_insert_with(HashMap::new)
            .entry(opening)
            .or_insert(value)
            .clone()
    }

    /// Empties the current opening's slot.
    pub fn clear(&self) {
        let opening = current().opening;
        if let Some(map) = self.held().as_mut() {
            map.remove(&opening);
        }
    }

    /// Empties the current opening's slot when it still holds what `mine` recognizes.
    pub fn clear_if(&self, mine: impl FnOnce(&T) -> bool) {
        let opening = current().opening;
        let mut held = self.held();
        if let Some(map) = held.as_mut() {
            if map.get(&opening).is_some_and(mine) {
                map.remove(&opening);
            }
        }
    }

    /// Removes the entry belonging to `opening` (for example, when a [`BotScope`] closes).
    pub fn evict_opening(&self, opening: u64) {
        if let Some(map) = self.held().as_mut() {
            map.remove(&opening);
        }
    }

    /// Runs `use_value` on the current opening's value, a new default one at first.
    pub fn with<R>(&self, use_value: impl FnOnce(&mut T) -> R) -> R
    where
        T: Default,
    {
        let opening = current().opening;
        let mut held = self.held();
        let map = held.get_or_insert_with(HashMap::new);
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
        let t_default = default_scope.spawn(async {
            (crate::hub_env::active_bot(), SLOT.get())
        });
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
}
