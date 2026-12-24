//! The bot whose hub runs in this process, and the process-wide state that belongs to it.
//!
//! A daemon hosts one bot at a time and moves to another without a restart, so whatever the hub
//! keeps in a static outlives the bot it was made for. State that describes one bot (its
//! settings, stores, sessions, approvals) is kept in a [`BotSlot`], which is empty again for the
//! next one. State of the machine (executable paths, machine id, sockets) stays a plain static.
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::supervisor_home::SupervisorId;

/// A non-default bot and the entries of its own env file.
type OwnEnv = (SupervisorId, Arc<BTreeMap<String, String>>);

#[derive(Debug, Clone)]
pub(crate) struct RunningBot {
    /// Which opening of a bot's hub this is; it moves on every switch and close.
    opening: u64,
    /// `None` for the `default` bot.
    pub(crate) own: Option<OwnEnv>,
}

static RUNNING: RwLock<RunningBot> = RwLock::new(RunningBot {
    opening: 0,
    own: None,
});

tokio::task_local! {
    static CARRIED: RunningBot;
}

/// The bot of the calling task: the one [`carry`] keeps for it, else the one running now.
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
        running.opening += 1;
    }
    running.own = own;
}

/// Ends the running bot: its hub closed, so every [`BotSlot`] is empty, for the same bot too.
pub fn leave() {
    let mut running = RUNNING.write().unwrap_or_else(PoisonError::into_inner);
    running.opening += 1;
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

/// Process-wide state of the running bot. Another opening finds it empty, and what a task of an
/// ended one still writes is dropped.
#[derive(Debug)]
pub struct BotSlot<T>(Mutex<Option<(u64, T)>>);

impl<T> Default for BotSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> BotSlot<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn held(&self) -> MutexGuard<'_, Option<(u64, T)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, value: T) {
        let opening = current().opening;
        let mut held = self.held();
        if held.as_ref().is_none_or(|(of, _)| *of <= opening) {
            *held = Some((opening, value));
        }
    }

    pub fn get(&self) -> Option<T>
    where
        T: Clone,
    {
        let opening = current().opening;
        self.held()
            .as_ref()
            .filter(|(of, _)| *of == opening)
            .map(|(_, value)| value.clone())
    }

    /// Empties the slot when it still holds what `mine` recognizes.
    pub fn clear_if(&self, mine: impl FnOnce(&T) -> bool) {
        let mut held = self.held();
        if held.as_ref().is_some_and(|(_, value)| mine(value)) {
            *held = None;
        }
    }

    /// Runs `use_value` on the running bot's value, a new default one at first.
    pub fn with<R>(&self, use_value: impl FnOnce(&mut T) -> R) -> R
    where
        T: Default,
    {
        let opening = current().opening;
        let mut held = self.held();
        match held.as_ref().map(|(of, _)| of.cmp(&opening)) {
            Some(Ordering::Greater) => return use_value(&mut T::default()),
            Some(Ordering::Equal) => {}
            Some(Ordering::Less) | None => *held = None,
        }
        use_value(&mut held.get_or_insert_with(|| (opening, T::default())).1)
    }
}
