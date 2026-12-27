//! Live omo turns by session, so `/omo-stop` can interrupt one and `/omo-steer` can inject
//! guidance into it (omo-gateway's `active_turns`). A turn registers for as long as it runs;
//! the durable session id and hub-local turn id arrive after mhc opens the session.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use tokio::sync::watch;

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
    /// Tests share this registry; [`stop_all`] of one test must not end another's turn.
    #[cfg(any(test, feature = "test-support"))]
    thread: std::thread::ThreadId,
}

fn turns() -> &'static Mutex<(u64, HashMap<String, Entry>)> {
    static TURNS: OnceLock<Mutex<(u64, HashMap<String, Entry>)>> = OnceLock::new();
    TURNS.get_or_init(|| Mutex::new((0, HashMap::new())))
}

/// Reads the count behind [`CommandReply`]. A test counts those of its own thread.
fn command_replies<T>(read: impl FnOnce(&Arc<()>) -> T) -> T {
    #[cfg(not(any(test, feature = "test-support")))]
    {
        static REPLIES: OnceLock<Arc<()>> = OnceLock::new();
        read(REPLIES.get_or_init(Arc::default))
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        thread_local! {
            static REPLIES: Arc<()> = Arc::default();
        }
        REPLIES.with(read)
    }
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
            _counted: command_replies(Arc::clone),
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
        let mut guard = turns().lock().expect("turn registry");
        if guard
            .1
            .get(&self.key)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            guard.1.remove(&self.key);
        }
    }
}

pub fn begin(key: &str, channel: &str) -> TurnGuard {
    let (cancel, stop) = watch::channel(false);
    let mut guard = turns().lock().expect("turn registry");
    guard.0 += 1;
    let generation = guard.0;
    guard.1.insert(
        key.to_owned(),
        Entry {
            channel: channel.to_owned(),
            thread_id: None,
            owners: false,
            cancel,
            awaited: Weak::new(),
            generation,
            #[cfg(any(test, feature = "test-support"))]
            thread: std::thread::current().id(),
        },
    );
    TurnGuard {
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
    if let Some(entry) = turns().lock().expect("turn registry").1.get_mut(key) {
        entry.thread_id = Some(thread_id.to_owned());
        entry.owners = owners;
    }
    #[cfg(any(test, feature = "test-support"))]
    registry_changes().send_modify(|version| *version += 1);
}

#[cfg(any(test, feature = "test-support"))]
fn registry_changes() -> &'static watch::Sender<u64> {
    static CHANGES: OnceLock<watch::Sender<u64>> = OnceLock::new();
    CHANGES.get_or_init(|| watch::channel(0).0)
}

/// Fires once `/omo-stop` asks for this session's turn to end.
pub fn cancelled(key: &str) -> Option<watch::Receiver<bool>> {
    turns()
        .lock()
        .expect("turn registry")
        .1
        .get(key)
        .map(|entry| entry.cancel.subscribe())
}

/// Asks the running turn of `key` to stop. False when nothing runs there.
pub fn stop(key: &str) -> bool {
    match turns().lock().expect("turn registry").1.get(key) {
        Some(entry) => {
            entry.cancel.send_replace(true);
            true
        }
        None => false,
    }
}

/// A turn that [`stop_all`] asked to stop. The stop waits for it for as long as this is held.
#[derive(Debug)]
pub struct StoppedTurn {
    /// Closed once the turn left the registry.
    left: watch::Receiver<bool>,
    _awaited: Arc<()>,
}

/// Asks every running turn except `keep`, the one carrying the request, to stop. Returns them for
/// [`settled`].
pub fn stop_all(keep: Option<&str>) -> Vec<StoppedTurn> {
    let mut registry = turns().lock().expect("turn registry");
    let others = registry
        .1
        .iter_mut()
        .filter(|(key, _)| Some(key.as_str()) != keep);
    #[cfg(any(test, feature = "test-support"))]
    let others = others.filter(|(_, entry)| entry.thread == std::thread::current().id());
    others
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
}

/// Whether a stop waits for a turn that is still registered, or the reply to a command that may
/// show a question is not stored yet.
pub fn stop_waits() -> bool {
    if command_replies(Arc::strong_count) > 1 {
        return true;
    }
    let registry = turns().lock().expect("turn registry");
    let entries = registry.1.values();
    #[cfg(any(test, feature = "test-support"))]
    let entries = entries.filter(|entry| entry.thread == std::thread::current().id());
    entries
        .map(|entry| entry.awaited.strong_count())
        .sum::<usize>()
        > 0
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
    turns().lock().expect("turn registry").1.contains_key(key)
}

/// The thread of the running turn, once the harness named it, and whether the turn has the
/// owner's rights.
pub fn thread(key: &str) -> Option<(String, bool)> {
    let guard = turns().lock().expect("turn registry");
    let entry = guard.1.get(key)?;
    Some((entry.thread_id.clone()?, entry.owners))
}

/// Sessions with a running turn in `channel`, for a slash command typed at the channel's top level.
pub fn active_in_channel(channel: &str) -> Vec<String> {
    let mut keys: Vec<String> = turns()
        .lock()
        .expect("turn registry")
        .1
        .iter()
        .filter(|(_, entry)| entry.channel == channel)
        .map(|(key, _)| key.clone())
        .collect();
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
