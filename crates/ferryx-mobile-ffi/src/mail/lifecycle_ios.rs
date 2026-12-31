//! The UIKit side of the background grace period: a background task holds off suspension while
//! the workers wind down, and the application state tells a real background from an inactive app.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_ui_kit::{UIApplication, UIApplicationState, UIBackgroundTaskInvalid};

use crate::platform::on_main;

pub struct BackgroundTask {
    identifier: Arc<AtomicUsize>,
}

fn invalid() -> usize {
    // SAFETY: a constant UIKit exports.
    unsafe { UIBackgroundTaskInvalid }
}

/// Ends the task once, whoever comes first: the caller or UIKit's expiry.
fn finish(identifier: &AtomicUsize, main: MainThreadMarker) {
    let task = identifier.swap(invalid(), Ordering::SeqCst);
    if task != invalid() {
        UIApplication::sharedApplication(main).endBackgroundTask(task);
    }
}

impl BackgroundTask {
    pub fn begin() -> Self {
        let identifier = Arc::new(AtomicUsize::new(invalid()));
        let slot = Arc::clone(&identifier);
        let begin = move |main: MainThreadMarker| {
            let expired = Arc::clone(&slot);
            let handler = RcBlock::new(move || {
                // UIKit calls the expiry handler on the main thread.
                if let Some(main) = MainThreadMarker::new() {
                    finish(&expired, main);
                }
            });
            let task = UIApplication::sharedApplication(main)
                .beginBackgroundTaskWithExpirationHandler(Some(&handler));
            slot.store(task, Ordering::SeqCst);
        };
        on_main(begin);
        Self { identifier }
    }

    pub fn end(self) {
        let identifier = self.identifier;
        on_main(move |main| finish(&identifier, main));
    }
}

pub async fn in_background() -> bool {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    on_main(move |main| {
        let state = UIApplication::sharedApplication(main).applicationState();
        let _ = sender.send(state == UIApplicationState::Background);
    });
    // Without an answer the workers stop: they must not outlive the foreground.
    receiver.await.unwrap_or(true)
}

/// Whether iOS launched the process for a background event. Call on the main thread.
pub fn launched_in_background() -> bool {
    MainThreadMarker::new().is_some_and(|main| {
        UIApplication::sharedApplication(main).applicationState() == UIApplicationState::Background
    })
}
