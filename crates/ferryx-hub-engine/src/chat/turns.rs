//! Live omo turns by session, so `/omo-stop` can interrupt one and `/omo-steer` can inject
//! guidance into it (omo-gateway's `active_turns`). A turn registers for as long as it runs;
//! the durable session id and hub-local turn id arrive after mhc opens the session.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;

use crate::running_bot::BotScope;
use crate::supervisor_home::SupervisorId;

#[derive(Debug)]
struct Entry {
    channel: String,
    thread_id: Option<String>,
    /// Set for a turn with the owner's rights.
    owners: bool,
    cancel: watch::Sender<bool>,
    /// Alive while a [`stop_all`] waits for this turn ([`StoppedTurn`]).
    awaited: Weak<()>,
    generation: u64,
}

/// What one hub runs. Hubs in one process name their turns alike, an app turn by the request id its
/// client chose, so none finds or stops a turn of another.
#[derive(Debug, Default)]
struct HubTurns {
    running: HashMap<String, Entry>,
    /// Counts the [`CommandReply`]s, each a clone.
    replies: Arc<()>,
}

/// The bot whose hub it is. A turn may outlive its hub: the next hub of that bot still stops it.
#[cfg(not(any(test, feature = "test-support")))]
type Hub = SupervisorId;
/// Each test runs hubs of its own on its own thread.
#[cfg(any(test, feature = "test-support"))]
type Hub = (SupervisorId, std::thread::ThreadId);

/// The hub of the calling task.
fn hub() -> Hub {
    let bot = BotScope::current().bot_id();
    #[cfg(not(any(test, feature = "test-support")))]
    {
        bot
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        (bot, std::thread::current().id())
    }
}

fn with_turns<T>(hub: Hub, use_turns: impl FnOnce(&mut HubTurns) -> T) -> T {
    static HUBS: LazyLock<Mutex<HashMap<Hub, HubTurns>>> = LazyLock::new(Mutex::default);
    let mut hubs = HUBS.lock().expect("turn registry");
    use_turns(hubs.entry(hub).or_default())
}

/// Held from before a command of the owner runs until its reply is stored: that reply shows the
/// questions the command gave back, so nothing else posts them meanwhile ([`stop_waits`]).
#[derive(Debug)]
pub struct CommandReply {
    _counted: Arc<()>,
}

impl CommandReply {
    pub fn begin() -> Self {
        Self {
            _counted: with_turns(hub(), |turns| Arc::clone(&turns.replies)),
        }
    }
}

tokio::task_local! {
    static CURRENT: String;
}

/// Removes the registration when the turn ends, unless a newer turn of the session replaced it. A
/// turn that answers the owner holds it until his request is settled: [`settled`] waits for that.
#[derive(Debug)]
pub struct TurnGuard {
    hub: Hub,
    key: String,
    generation: u64,
    stop: watch::Receiver<bool>,
}

impl TurnGuard {
    /// Turns true once the owner asks this turn to stop.
    pub fn stop(&self) -> watch::Receiver<bool> {
        self.stop.clone()
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        with_turns(self.hub.clone(), |turns| {
            let entry = turns.running.get(&self.key);
            if entry.is_some_and(|entry| entry.generation == self.generation) {
                turns.running.remove(&self.key);
            }
        });
    }
}

pub fn begin(key: &str, channel: &str) -> TurnGuard {
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    let (cancel, stop) = watch::channel(false);
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    let entry = Entry {
        channel: channel.to_owned(),
        thread_id: None,
        owners: false,
        cancel,
        awaited: Weak::new(),
        generation,
    };
    let hub = hub();
    with_turns(hub.clone(), |turns| {
        turns.running.insert(key.to_owned(), entry);
    });
    TurnGuard {
        hub,
        key: key.to_owned(),
        generation,
        stop,
    }
}

/// Runs `future` (one turn) with `key` visible to the engine client.
pub async fn scope<F: std::future::Future>(key: String, future: F) -> F::Output {
    CURRENT.scope(key, future).await
}

pub fn current_key() -> Option<String> {
    CURRENT.try_with(Clone::clone).ok()
}

/// The harness accepted the turn: its thread is what `/omo-steer` names.
pub fn started(key: &str, thread_id: &str, owners: bool) {
    with_turns(hub(), |turns| {
        if let Some(entry) = turns.running.get_mut(key) {
            entry.thread_id = Some(thread_id.to_owned());
            entry.owners = owners;
        }
    });
}

/// Fires once `/omo-stop` asks for this session's turn to end.
pub fn cancelled(key: &str) -> Option<watch::Receiver<bool>> {
    with_turns(hub(), |turns| {
        let entry = turns.running.get(key)?;
        Some(entry.cancel.subscribe())
    })
}

/// Asks the running turn of `key` to stop. False when nothing runs there.
pub fn stop(key: &str) -> bool {
    with_turns(hub(), |turns| match turns.running.get(key) {
        Some(entry) => {
            entry.cancel.send_replace(true);
            true
        }
        None => false,
    })
}

/// A turn that [`stop_all`] asked to stop. The stop waits for it for as long as this is held.
#[derive(Debug)]
pub struct StoppedTurn {
    /// Closed once the turn left the registry.
    left: watch::Receiver<bool>,
    _awaited: Arc<()>,
}

/// Asks every running turn of this hub except `keep`, the one carrying the request, to stop.
/// Returns them for [`settled`].
pub fn stop_all(keep: Option<&str>) -> Vec<StoppedTurn> {
    with_turns(hub(), |turns| {
        turns
            .running
            .iter_mut()
            .filter(|(key, _)| Some(key.as_str()) != keep)
            .map(|(_, entry)| {
                entry.cancel.send_replace(true);
                // Two stops at once share the mark, so it lasts until both are done with the turn.
                let awaited = entry.awaited.upgrade().unwrap_or_default();
                entry.awaited = Arc::downgrade(&awaited);
                StoppedTurn {
                    left: entry.cancel.subscribe(),
                    _awaited: awaited,
                }
            })
            .collect()
    })
}

/// Whether a stop of this hub waits for a turn that is still registered, or the reply to a command
/// that may show a question is not stored yet.
pub fn stop_waits() -> bool {
    with_turns(hub(), |turns| {
        let mut running = turns.running.values();
        Arc::strong_count(&turns.replies) > 1
            || running.any(|entry| entry.awaited.strong_count() > 0)
    })
}

/// Waits at most `within` until each of `turns` left the registry; how many did not.
pub async fn settled(turns: Vec<StoppedTurn>, within: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + within;
    let mut running = 0;
    for mut turn in turns {
        // The sender goes with the registration.
        let left = async { while turn.left.changed().await.is_ok() {} };
        if tokio::time::timeout_at(deadline, left).await.is_err() {
            running += 1;
        }
    }
    running
}

pub fn is_active(key: &str) -> bool {
    with_turns(hub(), |turns| turns.running.contains_key(key))
}

/// The thread of the running turn, once the harness named it, and whether the turn has the
/// owner's rights.
pub fn thread(key: &str) -> Option<(String, bool)> {
    with_turns(hub(), |turns| {
        let entry = turns.running.get(key)?;
        Some((entry.thread_id.clone()?, entry.owners))
    })
}

/// Sessions with a running turn in `channel`, for a slash command typed at the channel's top level.
pub fn active_in_channel(channel: &str) -> Vec<String> {
    let mut keys: Vec<String> = with_turns(hub(), |turns| {
        turns
            .running
            .iter()
            .filter(|(_, entry)| entry.channel == channel)
            .map(|(key, _)| key.clone())
            .collect()
    });
    keys.sort();
    keys
}
