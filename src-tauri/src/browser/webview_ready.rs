//! Whether a new system webview can run scripts yet.
//!
//! wry queues every `eval` a WKWebView (macOS) or WebKitGTK (Linux) webview gets before its first
//! navigation commits, runs the queue without callbacks on that commit, and drops the callback.
//! An evaluation issued right after the webview is created therefore never answers: Ferryx saw it
//! as "webview evaluation was cancelled" when a controller leased a suspended tab, which creates
//! the tab's webview, and evaluated in it at once (F3 final run r2, todo 73).
//!
//! A webview is registered here when it is created and marked ready by its first page-load event;
//! evaluations wait for that, bounded by the caller. A webview that was never registered (Ferryx's
//! own windows, a session that existed before) is ready.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::watch;

fn pending() -> &'static Mutex<HashMap<String, watch::Sender<bool>>> {
    static PENDING: OnceLock<Mutex<HashMap<String, watch::Sender<bool>>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers the webview `label` as created but not yet able to evaluate.
pub fn expect(label: &str) {
    pending()
        .lock()
        .insert(label.to_string(), watch::channel(false).0);
}

/// The webview `label` committed a navigation (or went away): its evaluations no longer wait.
pub fn mark_ready(label: &str) {
    if let Some(sender) = pending().lock().remove(label) {
        sender.send_replace(true);
    }
}

/// Waits until the webview `label` can evaluate, for at most `timeout`. True when it can; false
/// when the timeout passed first, and the caller evaluates anyway (as it did before this wait).
pub async fn wait(label: &str, timeout: Duration) -> bool {
    let Some(mut receiver) = pending().lock().get(label).map(watch::Sender::subscribe) else {
        return true;
    };
    let waited = tokio::time::timeout(timeout, receiver.wait_for(|ready| *ready)).await;
    match waited {
        Ok(_) => true,
        Err(_elapsed) => {
            tracing::warn!(
                label,
                "the webview had not committed a page; evaluating anyway"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll};

    fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(std::task::Waker::noop()))
    }

    #[tokio::test]
    async fn a_webview_nobody_registered_evaluates_at_once() {
        assert!(wait("never-registered", Duration::ZERO).await);
    }

    /// Todo 73: an evaluation in a just-created webview waits for its first commit, then runs.
    #[tokio::test]
    async fn an_evaluation_waits_for_the_first_commit_of_a_new_webview() {
        let label = "ready-test-commit";
        expect(label);
        let mut waiting = pin!(wait(label, Duration::from_secs(30)));
        assert!(poll_once(waiting.as_mut()).is_pending(), "no commit yet");
        mark_ready(label);
        assert_eq!(poll_once(waiting.as_mut()), Poll::Ready(true));
        assert!(wait(label, Duration::ZERO).await, "ready stays ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_webview_that_never_commits_stops_holding_evaluations_back() {
        let label = "ready-test-never";
        expect(label);
        assert!(!wait(label, Duration::from_secs(5)).await);
        mark_ready(label);
    }
}
