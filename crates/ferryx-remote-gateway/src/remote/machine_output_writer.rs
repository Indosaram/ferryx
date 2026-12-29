//! Machine writer admission; guards at the caller survive send AND flush.
use crate::terminal::output_hub::machine_output::{MachineOutputError, MACHINE_FRAME_OVERHEAD};
use axum::extract::ws::Message;
use futures_util::{Sink, SinkExt};
use std::time::Duration;
use tokio::sync::watch;

pub const WS_HEADER_BYTES: usize = 10;
pub const CONTROL_SLOT_BYTES: usize = 1024;

pub fn machine_control(message: Message) -> Result<Message, ()> {
    let bytes = match &message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) | Message::Ping(bytes) | Message::Pong(bytes) => bytes.len(),
        Message::Close(frame) => frame.as_ref().map_or(0, |frame| 2 + frame.reason.len()),
    };
    if bytes + WS_HEADER_BYTES > CONTROL_SLOT_BYTES {
        return Err(());
    }
    Ok(message)
}

pub fn machine_frame(frame: Vec<u8>, payload: usize) -> Result<Message, ()> {
    if frame.len().saturating_sub(payload) + WS_HEADER_BYTES > MACHINE_FRAME_OVERHEAD {
        return Err(());
    }
    Ok(Message::Binary(frame.into()))
}

/// How long one message may take: a fixed grace plus its size at the slowest link still served, so
/// a large frame that keeps moving is not cut off while a peer that takes nothing still is.
pub fn send_limit(message: &Message) -> Duration {
    const GRACE: Duration = Duration::from_secs(10);
    const MIN_BYTES_PER_SEC: u64 = 16 * 1024;
    let bytes = match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) => bytes.len(),
        _ => 0,
    };
    GRACE + Duration::from_secs(bytes as u64 / MIN_BYTES_PER_SEC)
}

/// Completes once the session's output closed. An overflow does not complete it: the frame being
/// written is still valid, and the caller resynchronizes after it.
async fn output_closed(termination: &mut watch::Receiver<Option<MachineOutputError>>) {
    let closed = termination
        .wait_for(|state| *state == Some(MachineOutputError::Closed))
        .await
        .is_ok();
    // The hub drops an overflowed sender without marking it closed.
    if !closed && *termination.borrow() == Some(MachineOutputError::Overflow) {
        std::future::pending::<()>().await;
    }
}

pub async fn machine_send<S>(
    sender: &mut S,
    message: Message,
    termination: &mut watch::Receiver<Option<MachineOutputError>>,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    let limit = send_limit(&message);
    tokio::select! {
        biased;
        () = output_closed(termination) => Err(()),
        result = tokio::time::timeout(limit, async {
            sender.send(message).await.map_err(|_| ())?;
            sender.flush().await.map_err(|_| ())
        }) => result.map_err(|_| ())?,
    }
}
