//! The UIKit side of the background grace period: a background task holds off suspension while
//! the workers wind down, and the application state tells a real background from an inactive app.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_ui_kit::{UIApplication, UIApplicationState, UIBackgroundTaskInvalid};

pub struct BackgroundTask<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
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

impl<R: tauri::Runtime> BackgroundTask<R> {
    pub fn begin(app: &tauri::AppHandle<R>) -> Self {
        let identifier = Arc::new(AtomicUsize::new(invalid()));
        let slot = Arc::clone(&identifier);
        let scheduled = app.run_on_main_thread(move || {
            let Some(main) = MainThreadMarker::new() else {
                return;
            };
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
        });
        if let Err(error) = scheduled {
            eprintln!("no iOS background task for mail: {error}");
        }
        Self {
            app: app.clone(),
            identifier,
        }
    }

    pub fn end(self) {
        let identifier = self.identifier;
        let scheduled = self.app.run_on_main_thread(move || {
            if let Some(main) = MainThreadMarker::new() {
                finish(&identifier, main);
            }
        });
        if let Err(error) = scheduled {
            eprintln!("the iOS background task for mail was not ended: {error}");
        }
    }
}

pub async fn in_background<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> bool {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let scheduled = app.run_on_main_thread(move || {
        if let Some(main) = MainThreadMarker::new() {
            let state = UIApplication::sharedApplication(main).applicationState();
            let _ = sender.send(state == UIApplicationState::Background);
        }
    });
    // Without an answer the workers stop: they must not outlive the foreground.
    scheduled.is_err() || receiver.await.unwrap_or(true)
}

/// Whether iOS launched the process for a background event. Call on the main thread.
pub fn launched_in_background() -> bool {
    MainThreadMarker::new().is_some_and(|main| {
        UIApplication::sharedApplication(main).applicationState() == UIApplicationState::Background
    })
}
