//! Panes the daemon resumes by itself: role panes (supervisor, channel, job) whose process ended
//! with a daemon crash, a reboot or the end of a hub generation, and that run again, under the
//! same session id, once this computer holds the supervisor lease.
//!
//! While such a pane is held its queued sends wait instead of failing with `SESSION_EXITED`, and
//! the typing gate treats it as an agent that is still starting: nothing is typed into it. The
//! hold ends when the pane runs again (its real liveness decides from then on) or when it will
//! not come back (it cannot be resumed, another computer took the supervisor over); every
//! release is broadcast so the send queue looks at that pane again.
//!
//! The daemon declares at boot that it is loading its holds ([`ResumeHolds::begin_loading`]):
//! until [`ResumeHolds::loaded`], every pane counts as held, because none can yet be told from a
//! pane that is about to be resumed. A process that never begins loading holds nothing.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::broadcast;

/// What a release tells the send queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Released {
    /// This pane is no longer held.
    Session(String),
    /// Loading finished: every pane not held now is judged by its real liveness again.
    All,
}

#[derive(Debug, Default)]
struct State {
    /// Daemons of this process that are still loading their holds.
    loading: usize,
    held: HashSet<String>,
}

#[derive(Debug)]
pub struct ResumeHolds {
    state: RwLock<State>,
    released: broadcast::Sender<Released>,
}

impl Default for ResumeHolds {
    fn default() -> Self {
        Self {
            state: RwLock::new(State::default()),
            released: broadcast::channel(256).0,
        }
    }
}

impl ResumeHolds {
    /// Until the matching [`Self::loaded`], every pane counts as held.
    pub fn begin_loading(&self) {
        self.state.write().loading += 1;
    }

    /// The panes the daemon will resume. Ends the loading [`Self::begin_loading`] began.
    pub fn loaded(&self, sessions: impl IntoIterator<Item = String>) {
        {
            let mut state = self.state.write();
            state.held.extend(sessions);
            state.loading = state.loading.saturating_sub(1);
        }
        let _ = self.released.send(Released::All);
    }

    /// Holds `session_id` from now on (a role pane parked at the end of a hub generation).
    pub fn hold(&self, session_id: &str) {
        self.state.write().held.insert(session_id.to_string());
    }

    /// Ends the hold of `session_id`. Releasing a pane that was not held changes nothing and
    /// tells nobody.
    pub fn release(&self, session_id: &str) {
        if self.state.write().held.remove(session_id) {
            let _ = self
                .released
                .send(Released::Session(session_id.to_string()));
        }
    }

    pub fn is_held(&self, session_id: &str) -> bool {
        let state = self.state.read();
        state.loading > 0 || state.held.contains(session_id)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Released> {
        self.released.subscribe()
    }
}

/// This process's holds. Session ids are unique, so the daemons of one test process share them
/// without meeting.
pub fn holds() -> Arc<ResumeHolds> {
    static HOLDS: std::sync::OnceLock<Arc<ResumeHolds>> = std::sync::OnceLock::new();
    Arc::clone(HOLDS.get_or_init(Arc::default))
}

/// Whether `session_id` waits for the daemon to resume it.
pub fn is_held(session_id: &str) -> bool {
    holds().is_held(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_never_loads_holds_nothing() {
        let holds = ResumeHolds::default();
        assert!(!holds.is_held("pane"));
    }

    #[test]
    fn every_pane_is_held_while_loading_and_only_the_loaded_ones_after() {
        let holds = ResumeHolds::default();
        let mut released = holds.subscribe();
        holds.begin_loading();
        holds.release("gone");
        assert!(holds.is_held("gone"));
        holds.loaded(["supervisor".to_string()]);
        assert!(holds.is_held("supervisor"));
        assert!(!holds.is_held("gone"));
        assert_eq!(released.try_recv().unwrap(), Released::All);
    }

    #[test]
    fn a_release_is_told_once_and_only_for_a_held_pane() {
        let holds = ResumeHolds::default();
        let mut released = holds.subscribe();
        holds.hold("channel");
        holds.release("other");
        holds.release("channel");
        holds.release("channel");
        assert_eq!(
            released.try_recv().unwrap(),
            Released::Session("channel".into())
        );
        assert!(released.try_recv().is_err());
        assert!(!holds.is_held("channel"));
    }
}
