//! Credentials of the car surfaces, and Live Voice.

use std::sync::Arc;

use super::EventQueue;
use crate::car_bridge::{
    self, CarCredentials, CarError, CarErrorCode, CarLiveStartRequest, CarLiveStartResponse,
    CarStore, LiveVoiceEvents,
};
use crate::runtime::{run, run_blocking};

/// [`CarError`] as JavaScript gets it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CarCallError {
    #[error("{message}")]
    Refused {
        code: CarErrorCode,
        message: String,
        /// The machine that holds the supervisor, when this one is on standby.
        holder_machine_id: Option<String>,
        holder_label: Option<String>,
        /// The HTTP status of the refusal, when there was an answer.
        status: Option<u16>,
    },
}

impl From<CarError> for CarCallError {
    fn from(error: CarError) -> Self {
        Self::Refused {
            code: error.code,
            message: error.message,
            holder_machine_id: error.holder_machine_id,
            holder_label: error.holder_label,
            status: error.status,
        }
    }
}

/// Keeps what CarPlay, Android Auto and Live Voice sign in with while the app is not running.
#[uniffi::export]
pub async fn sync_car_credentials(credentials: CarCredentials) -> Result<(), CarCallError> {
    run(async move { car_bridge::sync_credentials(CarStore::phone()?, credentials).await }).await?;
    Ok(())
}

/// Forgets them and the cached device tokens, on sign-out.
#[uniffi::export]
pub async fn clear_car_credentials() -> Result<(), CarCallError> {
    run(async { car_bridge::clear_credentials(CarStore::phone()?).await }).await?;
    Ok(())
}

impl LiveVoiceEvents for EventQueue {
    fn on_event(&self, event_json: String) {
        self.send(event_json);
    }
}

/// Starts a Live Voice session. On Android the foreground service owns the audio.
#[uniffi::export]
pub async fn start_live_voice(
    request: CarLiveStartRequest,
    events: Arc<dyn LiveVoiceEvents>,
) -> Result<CarLiveStartResponse, CarCallError> {
    let events = Arc::new(EventQueue::new(move |event| events.on_event(event)));
    Ok(
        run(async move { car_bridge::start_live_voice(CarStore::phone()?, request, events).await })
            .await?,
    )
}

/// Interrupts what the assistant is saying.
#[uniffi::export]
pub async fn barge_in_live_voice(session_id: String) -> Result<(), CarCallError> {
    run_blocking(move || car_bridge::barge_in_live_voice(&session_id)).await?;
    Ok(())
}

#[uniffi::export]
pub async fn mute_live_voice(session_id: String, muted: bool) -> Result<(), CarCallError> {
    run_blocking(move || car_bridge::mute_live_voice(&session_id, muted)).await?;
    Ok(())
}

#[uniffi::export]
pub async fn stop_live_voice(session_id: String) -> Result<(), CarCallError> {
    run_blocking(move || car_bridge::stop_live_voice(&session_id)).await?;
    Ok(())
}
