use super::PresenceError;
use std::future::Future;
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_OUTPUT: u64 = 65_536;

// A dedicated runtime thread also permits callers already inside a Tokio runtime.
pub(super) fn blocking<T: Send>(
    future: impl Future<Output = Result<T, PresenceError>> + Send,
) -> Result<T, PresenceError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| PresenceError::Failed(error.to_string()))?
                    .block_on(future)
            })
            .join()
            .map_err(|_| PresenceError::Failed("presence worker panicked".into()))?
    })
}

pub(super) fn run(mut command: Command, timeout: Duration) -> Result<Output, PresenceError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    blocking(async move {
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| PresenceError::Unavailable(error.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PresenceError::Failed("missing child stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| PresenceError::Failed("missing child stderr pipe".into()))?;
        let result = tokio::time::timeout(timeout, async {
            tokio::try_join!(child.wait(), read_bounded(stdout), read_bounded(stderr))
        })
        .await;
        match result {
            Ok(Ok((status, stdout, stderr))) => Ok(Output {
                status,
                stdout,
                stderr,
            }),
            Ok(Err(error)) => {
                child
                    .kill()
                    .await
                    .map_err(|cleanup| PresenceError::Failed(cleanup.to_string()))?;
                Err(PresenceError::Failed(error.to_string()))
            }
            Err(_) => {
                child
                    .kill()
                    .await
                    .map_err(|error| PresenceError::Failed(error.to_string()))?;
                Err(PresenceError::Timeout)
            }
        }
    })
}

async fn read_bounded(reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).await?;
    if u64::try_from(bytes.len()).is_ok_and(|length| length > MAX_OUTPUT) {
        return Err(std::io::Error::other(
            "presence child output limit exceeded",
        ));
    }
    Ok(bytes)
}
