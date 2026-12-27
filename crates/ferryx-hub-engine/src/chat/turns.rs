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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_turn_registers_reports_ids_and_can_be_stopped() {
        let guard = begin("k-test-1", "C-test-1");
        assert!(is_active("k-test-1"));
        assert_eq!(active_in_channel("C-test-1"), vec!["k-test-1".to_owned()]);
        assert_eq!(thread("k-test-1"), None);
        started("k-test-1", "th", false);
        assert_eq!(thread("k-test-1"), Some(("th".to_owned(), false)));
        let mut rx = cancelled("k-test-1").unwrap();
        assert!(stop("k-test-1"));
        rx.changed().await.unwrap();
        assert!(*rx.borrow());
        drop(guard);
        assert!(!is_active("k-test-1"));
        assert!(!stop("k-test-1"));
        let seen = scope("k-test-2".into(), async { current_key() }).await;
        assert_eq!(seen.as_deref(), Some("k-test-2"));
        assert_eq!(current_key(), None);
    }

    #[tokio::test]
    async fn a_stop_waits_for_the_turns_it_ended_and_names_the_ones_that_go_on() {
        let ending = begin("k-test-4", "C");
        let _going_on = begin("k-test-5", "C");
        let kept = begin("k-test-6", "C");
        let stopped = stop_all(Some("k-test-6"));
        assert_eq!(stopped.len(), 2);
        assert!(stop_waits());
        assert!(!*kept.stop().borrow());
        assert!(*ending.stop().borrow());
        drop(ending);
        assert_eq!(settled(stopped, Duration::ZERO).await, 1);
        assert!(!stop_waits(), "it gave up on the turn that goes on");
    }

    #[test]
    fn a_reply_to_a_command_counts_until_the_last_one_is_stored() {
        let first = CommandReply::begin();
        let second = CommandReply::begin();
        drop(first);
        assert!(stop_waits());
        drop(second);
        assert!(!stop_waits());
    }

    /// Two hubs in one process get the same request id from their clients.
    #[test]
    fn a_hub_neither_finds_nor_stops_a_turn_of_another() {
        let other = BotScope::open(SupervisorId::parse("work").unwrap(), Some(Arc::default()));
        let mine = begin("app:req", "app");
        let theirs = other.scope_sync(|| begin("app:req", "app"));
        drop(other.scope_sync(|| begin("app:req-2", "app")));
        assert!(!other.scope_sync(|| is_active("app:req-2")));

        let stopped = stop_all(None);
        let reply = CommandReply::begin();
        assert_eq!(stopped.len(), 1);
        assert!(*mine.stop().borrow());
        assert!(!*theirs.stop().borrow());
        assert!(stop_waits());
        assert!(!other.scope_sync(stop_waits));
        drop((stopped, reply));

        // Its registration ends where it began, whoever drops it.
        drop(theirs);
        assert!(is_active("app:req"));
        assert!(!other.scope_sync(|| is_active("app:req")));
    }

    #[test]
    fn a_newer_turn_is_not_removed_by_an_older_guard() {
        let old = begin("k-test-3", "C");
        let new = begin("k-test-3", "C");
        drop(old);
        assert!(is_active("k-test-3"));
        drop(new);
        assert!(!is_active("k-test-3"));
    }
}
