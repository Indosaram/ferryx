use crate::ipc_error::IpcError;

pub async fn run_blocking<T, F>(operation: F) -> Result<T, IpcError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, IpcError> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| IpcError::internal(format!("blocking task failed: {error}")))?
}
