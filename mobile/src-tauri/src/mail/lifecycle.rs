//! Workers run while the app is in the foreground and stop a grace period after it leaves.
//! Stopping never cuts off a delivery in flight (see `ferryx_mail::host::sends_settled`).

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// How long workers keep running after the app leaves the foreground. iOS grants a background
/// task about 30 s, which also has to cover a delivery still in flight.
pub const BACKGROUND_GRACE: Duration = Duration::from_secs(20);
/// How much longer a suspension is held off for deliveries already under way.
pub const SEND_GRACE: Duration = Duration::from_secs(8);

pub trait Engine: Send + Sync {
    /// Starts the workers of an open store and returns true; false before it is opened. Blocking.
    fn start(&self) -> Result<bool, String>;
    fn stop(&self);
}

pub struct HostEngine;

impl Engine for HostEngine {
    fn start(&self) -> Result<bool, String> {
        if !ferryx_mail::host::is_open() {
            return Ok(false);
        }
        ferryx_mail::host::start_workers().map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn stop(&self) {
        ferryx_mail::host::stop_workers();
    }
}

struct State {
    generation: u64,
    foreground: bool,
    running: bool,
}

pub struct Lifecycle {
    engine: Box<dyn Engine>,
    state: Mutex<State>,
    /// Orders engine starts and stops, which block. The UI thread never takes it: the window
    /// events only touch `state`.
    transition: Mutex<()>,
}

impl Lifecycle {
    /// The app is launched into the foreground.
    pub fn new(engine: Box<dyn Engine>) -> Self {
        Self {
            engine,
            state: Mutex::new(State {
                generation: 0,
                foreground: true,
                running: false,
            }),
            transition: Mutex::new(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the generation to hand to [`Self::expire`] after the grace period.
    pub fn background(&self) -> u64 {
        let mut state = self.lock();
        state.generation += 1;
        state.foreground = false;
        state.generation
    }

    /// Returns whether the app was in the background, so the workers need a start.
    pub fn foreground(&self) -> bool {
        let mut state = self.lock();
        state.generation += 1;
        !std::mem::replace(&mut state.foreground, true)
    }

    /// Whether the background spell `generation` is still the current one.
    pub fn is_current(&self, generation: u64) -> bool {
        let state = self.lock();
        !state.foreground && state.generation == generation
    }

    /// Starts the workers unless the app is in the background. Blocking.
    pub fn start_if_foreground(&self) -> Result<(), String> {
        let _transition = self.transition();
        if !self.lock().foreground {
            return Ok(());
        }
        // A stop that falls due meanwhile waits and runs after this start.
        let started = self.engine.start()?;
        self.lock().running = started;
        Ok(())
    }

    pub fn in_front(&self) -> bool {
        self.lock().foreground
    }

    /// Whether the workers run with the app in front, so a hook can leave the sync to them. In
    /// the grace period they may be stopped before they reach the mail the hook is about.
    pub fn workers_in_front(&self) -> bool {
        let state = self.lock();
        state.running && state.foreground
    }

    fn transition(&self) -> MutexGuard<'_, ()> {
        self.transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The grace period of `generation` ended: stops the workers unless the app came back.
    /// Blocking.
    pub fn expire(&self, generation: u64) -> bool {
        let _transition = self.transition();
        if !self.is_current(generation) {
            return false;
        }
        // A return from here on queues its start behind this stop.
        self.engine.stop();
        self.lock().running = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Recording(Arc<Mutex<Vec<&'static str>>>);

    impl Engine for Recording {
        fn start(&self) -> Result<bool, String> {
            self.0.lock().unwrap().push("start");
            Ok(true)
        }

        fn stop(&self) {
            self.0.lock().unwrap().push("stop");
        }
    }

    #[test]
    fn a_return_within_the_grace_period_keeps_the_workers() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let lifecycle = Lifecycle::new(Box::new(Recording(Arc::clone(&log))));
        let generation = lifecycle.background();
        assert!(lifecycle.foreground());
        assert!(!lifecycle.expire(generation));
        assert!(!lifecycle.foreground(), "already in the foreground");
        assert!(log.lock().unwrap().is_empty());
    }

    struct SlowStop {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Engine for SlowStop {
        fn start(&self) -> Result<bool, String> {
            Ok(true)
        }

        fn stop(&self) {
            self.entered.send(()).unwrap();
            let release = self.release.lock().unwrap();
            release
                .recv_timeout(Duration::from_secs(5))
                .expect("release");
        }
    }

    #[test]
    fn a_stop_under_way_does_not_block_the_window_events() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lifecycle = Arc::new(Lifecycle::new(Box::new(SlowStop {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        })));
        let generation = lifecycle.background();
        let expiring = Arc::clone(&lifecycle);
        let stop = std::thread::spawn(move || expiring.expire(generation));
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stopping");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ui = Arc::clone(&lifecycle);
        std::thread::spawn(move || done_tx.send(ui.foreground()));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(true));

        release_tx.send(()).unwrap();
        assert!(stop.join().expect("stop"));
    }

    #[test]
    fn workers_stop_after_the_grace_period_and_restart_in_the_foreground() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let lifecycle = Lifecycle::new(Box::new(Recording(Arc::clone(&log))));
        let stale = lifecycle.background();
        let generation = lifecycle.background();
        assert!(!lifecycle.expire(stale));
        assert!(lifecycle.expire(generation));
        lifecycle.start_if_foreground().unwrap();
        assert_eq!(*log.lock().unwrap(), ["stop"], "no start in the background");
        assert!(!lifecycle.workers_in_front());
        assert!(lifecycle.foreground());
        lifecycle.start_if_foreground().unwrap();
        assert!(
            lifecycle.workers_in_front(),
            "a background hook leaves the sync to them"
        );
        lifecycle.background();
        assert!(
            !lifecycle.workers_in_front(),
            "a hook in the grace period syncs by itself"
        );
        assert_eq!(*log.lock().unwrap(), ["stop", "start"]);
    }
}
