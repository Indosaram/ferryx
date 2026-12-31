//! The one Tokio runtime of the process.
//!
//! JavaScript, JNI and Objective-C callers have no runtime of their own, so every core future and
//! blocking job runs here and never on the calling thread. A Tauri command may await a core future
//! on Tauri's runtime instead; both work.

use std::future::Future;
use std::sync::LazyLock;

use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::JoinHandle;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_multi_thread()
        .enable_all()
        .thread_name("ferryx-core")
        .build()
        .expect("the Tokio runtime starts")
});

pub fn handle() -> &'static Handle {
    RUNTIME.handle()
}

/// Runs `future` on the runtime without waiting for it.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    RUNTIME.spawn(future)
}

/// Runs blocking `work` (disk, keystore, JNI, HTTP) on a thread that may block.
pub fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    RUNTIME.spawn_blocking(work)
}

/// Waits for `future` on the current thread, which must not belong to a runtime.
pub fn block_on<F: Future>(future: F) -> F::Output {
    RUNTIME.block_on(future)
}

/// Runs an exported call on the runtime and awaits it from any executor. Dropping the returned
/// future does not cancel the call.
pub(crate) async fn run<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    joined(spawn(future).await)
}

/// As [`run`], for blocking work.
pub(crate) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    joined(spawn_blocking(work).await)
}

/// The runtime never shuts down and the task is never aborted, so a join error is a panic; it
/// goes on to the caller, where UniFFI turns it into an exception.
fn joined<T>(result: Result<T, tokio::task::JoinError>) -> T {
    result.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}
