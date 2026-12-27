//! Bounded execution of an OS background hook: the work gets a deadline inside the time the OS
//! grants, and the OS callback is completed exactly once, whichever of the work, the deadline or
//! the OS expiry handler comes first.

use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Kept back from the budget so a pass can end by itself before the watchdog gives up on it.
const MARGIN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookOutcome {
    /// A receive-only pass ran; `inserted` new messages were stored.
    Synced {
        inserted: usize,
    },
    /// The foreground workers are running and sync by themselves; no second pass was started.
    LeftToWorkers,
    /// Nothing is registered for the signal, or its kind is unknown.
    Ignored,
    TimedOut,
    Failed,
}

type Callback = Box<dyn FnOnce(HookOutcome) + Send>;

/// The OS callback of one hook. Only the first [`Self::finish`] reaches it.
pub struct Completion(Mutex<Option<Callback>>);

impl Completion {
    pub fn new(callback: impl FnOnce(HookOutcome) + Send + 'static) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(Box::new(callback)))))
    }

    /// Returns whether this call was the one that completed the hook.
    pub fn finish(&self, outcome: HookOutcome) -> bool {
        let callback = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match callback {
            Some(callback) => {
                callback(outcome);
                true
            }
            None => false,
        }
    }
}

/// Runs `work` on its own thread and returns within `budget`. Work that overruns is left behind
/// and its result dropped. Blocking.
pub fn run_bounded(
    budget: Duration,
    work: impl FnOnce(Instant) -> HookOutcome + Send + 'static,
) -> HookOutcome {
    if budget.is_zero() {
        return HookOutcome::TimedOut;
    }
    let deadline = Instant::now() + budget.saturating_sub(MARGIN.min(budget / 4));
    let (sender, receiver) = channel();
    let spawned = std::thread::Builder::new()
        .name("ferryx-push-hook".into())
        .spawn(move || {
            // The receiver is gone once the budget ran out.
            let _ = sender.send(work(deadline));
        });
    if let Err(error) = spawned {
        eprintln!("the push hook did not start: {error}");
        return HookOutcome::Failed;
    }
    match receiver.recv_timeout(budget) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => HookOutcome::TimedOut,
        // The work panicked.
        Err(RecvTimeoutError::Disconnected) => HookOutcome::Failed,
    }
}

/// [`run_bounded`] without blocking the caller: `completion` receives the outcome.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn complete_within(
    budget: Duration,
    completion: Arc<Completion>,
    work: impl FnOnce(Instant) -> HookOutcome + Send + 'static,
) {
    let on_failure = Arc::clone(&completion);
    let spawned = std::thread::Builder::new()
        .name("ferryx-push-watchdog".into())
        .spawn(move || {
            completion.finish(run_bounded(budget, work));
        });
    if let Err(error) = spawned {
        eprintln!("the push hook did not start: {error}");
        on_failure.finish(HookOutcome::Failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(10);

    fn recording() -> (Arc<Completion>, std::sync::mpsc::Receiver<HookOutcome>) {
        let (sender, receiver) = channel();
        let completion = Completion::new(move |outcome| sender.send(outcome).expect("receiver"));
        (completion, receiver)
    }

    #[test]
    fn a_repeated_callback_reaches_the_os_once() {
        let (completion, outcomes) = recording();
        assert!(completion.finish(HookOutcome::TimedOut));
        assert!(!completion.finish(HookOutcome::Synced { inserted: 3 }));
        assert_eq!(
            outcomes.try_iter().collect::<Vec<_>>(),
            [HookOutcome::TimedOut]
        );
    }

    #[test]
    fn an_expired_deadline_completes_without_starting_the_work() {
        let (completion, outcomes) = recording();
        complete_within(Duration::ZERO, completion, |_| panic!("no time to work"));
        assert_eq!(outcomes.recv_timeout(WAIT), Ok(HookOutcome::TimedOut));
    }

    #[test]
    fn overrunning_work_is_completed_at_the_deadline_and_its_late_result_dropped() {
        let (release, blocked) = channel::<()>();
        let (completion, outcomes) = recording();
        complete_within(Duration::from_millis(50), completion, move |_| {
            let _ = blocked.recv();
            HookOutcome::Synced { inserted: 1 }
        });
        assert_eq!(outcomes.recv_timeout(WAIT), Ok(HookOutcome::TimedOut));
        drop(release);
        // The only sender lived in the consumed callback.
        assert!(outcomes.recv_timeout(WAIT).is_err());
    }

    #[test]
    fn the_work_deadline_is_inside_the_budget_and_a_panic_is_a_failure() {
        let budget = Duration::from_secs(20);
        let outer = Instant::now() + budget;
        assert_eq!(
            run_bounded(budget, move |deadline| {
                assert!(deadline < outer);
                HookOutcome::Ignored
            }),
            HookOutcome::Ignored
        );
        assert_eq!(run_bounded(budget, |_| panic!("boom")), HookOutcome::Failed);
    }
}
