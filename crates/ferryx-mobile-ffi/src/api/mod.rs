//! The functions JavaScript calls. Each one is a thin call into a core module of this crate; the
//! Tauri commands of `mobile/src-tauri` are the same thin calls for the webview.
//!
//! JavaScript polls an exported future on its own thread, so everything that may block or wait
//! runs through [`crate::runtime`], also the calls that only take a lock.

mod mail;

pub use mail::*;

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::runtime;

/// A queue in front of a JavaScript listener, which hears the events in order. A call into
/// JavaScript waits for its thread, and that may be busy, suspended or gone after a reload: the
/// core module that sends an event must not wait with it.
struct EventQueue(UnboundedSender<String>);

impl EventQueue {
    fn new(deliver: impl Fn(String) + Send + 'static) -> Self {
        let (sender, mut events) = unbounded_channel();
        runtime::spawn_blocking(move || {
            while let Some(event) = events.blocking_recv() {
                deliver(event);
            }
        });
        Self(sender)
    }

    /// `false` once the listener is gone.
    fn send(&self, event: String) -> bool {
        self.0.send(event).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listener_that_does_not_answer_holds_no_sender_up() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (heard, order) = std::sync::mpsc::channel();
        let queue = EventQueue::new(move |event| {
            blocked.recv().expect("release");
            heard.send(event).expect("heard");
        });
        // Sent from this thread while the listener is stuck in its first call.
        for event in ["a", "b", "c"] {
            assert!(queue.send(event.to_string()));
        }
        assert!(order.try_recv().is_err());
        for _ in 0..3 {
            release.send(()).expect("listener");
        }
        assert_eq!(order.iter().take(3).collect::<String>(), "abc");
    }
}
