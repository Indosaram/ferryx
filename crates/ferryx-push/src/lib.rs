//! Push transports shared by the desktop gateway and the relay: APNs over HTTP/2, FCM HTTP v1,
//! and the content-free mail signals sent through them.

pub mod apns;
pub mod fcm;
pub mod service;
pub mod signal;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How one request to a provider ended, before any retry decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Attempt {
    Delivered,
    /// The provider says the device token is dead.
    Gone,
    /// The cached provider or access token was rejected and has been dropped.
    Reauthenticate(String),
    Retry {
        after: Option<Duration>,
        message: String,
    },
    Failed(String),
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `Retry-After` in its delta-seconds form.
pub(crate) fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse()
        .ok()
        .map(Duration::from_secs)
}

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}
