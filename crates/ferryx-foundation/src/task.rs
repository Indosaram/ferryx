//! Spawns that hand tokio a boxed future. tokio instantiates its task harness once per spawned
//! type, so passing unboxed futures costs compile time and memory at every call site.

use std::future::Future;
use std::pin::Pin;
use tokio::task::JoinHandle;

pub type BoxedTask<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type BoxedJob<R> = Box<dyn FnOnce() -> R + Send>;

/// For spawners that are not wrapped here: `JoinSet`, a runtime `Handle`, `tauri::async_runtime`.
pub fn boxed<F>(future: F) -> BoxedTask<F::Output>
where
    F: Future + Send + 'static,
{
    Box::pin(future)
}

/// [`boxed`] for blocking jobs.
pub fn boxed_job<F, R>(job: F) -> BoxedJob<R>
where
    F: FnOnce() -> R + Send + 'static,
{
    Box::new(job)
}

/// `tokio::spawn` of the boxed future.
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::task::spawn(boxed(future))
}

/// `tokio::task::spawn_blocking` of the boxed job.
#[track_caller]
pub fn spawn_blocking<F, R>(job: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(boxed_job(job))
}

#[cfg(test)]
mod tests {
    use super::{spawn, spawn_blocking};
    use tokio::sync::oneshot;

    fn panic_message(error: tokio::task::JoinError) -> &'static str {
        error.into_panic().downcast::<&'static str>().map_or("", |message| *message)
    }

    #[tokio::test]
    async fn a_panic_reaches_the_join_handle() {
        let task = spawn(async { panic!("task panic") });
        let job = spawn_blocking(|| panic!("job panic"));

        let task: Result<(), _> = task.await;
        let job: Result<(), _> = job.await;

        assert_eq!(panic_message(task.unwrap_err()), "task panic");
        assert_eq!(panic_message(job.unwrap_err()), "job panic");
    }

    #[tokio::test]
    async fn abort_drops_the_spawned_future() {
        let (started_tx, started_rx) = oneshot::channel();
        let (held_tx, mut held_rx) = oneshot::channel::<()>();
        let task = spawn(async move {
            let _held = held_tx;
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();

        task.abort();

        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            held_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }
}
