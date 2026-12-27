//! Live omo turns by session, so `/omo-stop` can interrupt one and `/omo-steer` can inject
//! guidance into it (omo-gateway's `active_turns`). A turn registers for as long as it runs;
//! the durable session id and hub-local turn id arrive after mhc opens the session.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use tokio::sync::watch;

#[derive(Debug)]
struct Entry {
    channel: String,
    thread_id: Option<String>,
    /// Set for a turn with the owner's rights.
    owners: bool,
    cancel: watch::Sender<bool>,
    generation: u64,
    /// Tests share this registry; [`stop_all`] of one test must not end another's turn.
    #[cfg(any(test, feature = "test-support"))]
    thread: std::thread::ThreadId,
}

fn turns() -> &'static Mutex<(u64, HashMap<String, Entry>)> {
    static TURNS: OnceLock<Mutex<(u64, HashMap<String, Entry>)>> = OnceLock::new();
    TURNS.get_or_init(|| Mutex::new((0, HashMap::new())))
}

tokio::task_local! {
    static CURRENT: String;
}

/// Removes the registration when the turn ends, unless a newer turn of the session replaced it.
#[derive(Debug)]
pub struct TurnGuard {
    key: String,
    generation: u64,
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
    let (cancel, _) = watch::channel(false);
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
            generation,
            #[cfg(any(test, feature = "test-support"))]
            thread: std::thread::current().id(),
        },
    );
    TurnGuard {
        key: key.to_owned(),
        generation,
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

/// Asks every running turn except `keep`, the one carrying the request, to stop.
pub fn stop_all(keep: Option<&str>) -> usize {
    let registry = turns().lock().expect("turn registry");
    let others = registry
        .1
        .iter()
        .filter(|(key, _)| Some(key.as_str()) != keep);
    #[cfg(any(test, feature = "test-support"))]
    let others = others.filter(|(_, entry)| entry.thread == std::thread::current().id());
    others
        .map(|(_, entry)| {
            entry.cancel.send_replace(true);
        })
        .count()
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
