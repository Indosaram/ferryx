use super::{process, PresenceError, PresenceMethod};
use ::windows::core::HSTRING;
use ::windows::Security::Credentials::UI::{
    UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
};
use std::future::IntoFuture;
use std::time::{Duration, Instant};

pub(super) fn confirm(reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
    process::blocking(async {
        let started = Instant::now();
        let availability = UserConsentVerifier::CheckAvailabilityAsync()
            .map_err(|error| PresenceError::Unavailable(error.to_string()))?;
        let available = match tokio::time::timeout(timeout, availability.clone().into_future())
            .await
        {
            Ok(result) => result.map_err(|error| PresenceError::Unavailable(error.to_string()))?,
            Err(_) => {
                availability
                    .Cancel()
                    .map_err(|error| PresenceError::Failed(error.to_string()))?;
                return Err(PresenceError::Timeout);
            }
        };
        match available {
            UserConsentVerifierAvailability::Available => {}
            unavailable => {
                return Err(PresenceError::Unavailable(format!(
                    "Windows Hello is not available: {unavailable:?}"
                )));
            }
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(PresenceError::Timeout)?;
        let verification = UserConsentVerifier::RequestVerificationAsync(&HSTRING::from(reason))
            .map_err(|error| PresenceError::Failed(error.to_string()))?;
        let result = match tokio::time::timeout(remaining, verification.clone().into_future()).await
        {
            Ok(result) => result.map_err(|error| PresenceError::Failed(error.to_string()))?,
            Err(_) => {
                verification
                    .Cancel()
                    .map_err(|error| PresenceError::Failed(error.to_string()))?;
                return Err(PresenceError::Timeout);
            }
        };
        match result {
            UserConsentVerificationResult::Verified => Ok(PresenceMethod::WindowsHello),
            UserConsentVerificationResult::Canceled
            | UserConsentVerificationResult::RetriesExhausted => Err(PresenceError::Denied),
            UserConsentVerificationResult::DeviceNotPresent
            | UserConsentVerificationResult::NotConfiguredForUser
            | UserConsentVerificationResult::DisabledByPolicy
            | UserConsentVerificationResult::DeviceBusy => Err(PresenceError::Unavailable(
                format!("Windows Hello cannot verify: {result:?}"),
            )),
            unknown => Err(PresenceError::Failed(format!(
                "unknown Windows Hello result: {unknown:?}"
            ))),
        }
    })
}
