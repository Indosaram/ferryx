//! Delivers a [`MailSignal`] to one device, retrying only while the signal is still worth it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::apns::{ApnsEnvironment, ApnsSender};
use crate::fcm::{FcmCredentials, FcmSender};
use crate::signal::{MailSignal, SealedMailEnvelope, SEALED_ALERT_TTL_SECS};
use crate::{non_empty_env, unix_now, Attempt};

const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy)]
pub enum Destination<'a> {
    Apns {
        environment: ApnsEnvironment,
        token: &'a str,
    },
    Fcm {
        token: &'a str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// APNs or FCM accepted the message.
    Delivered,
    /// The device token is dead; the caller deletes it.
    Gone,
    /// No credentials are configured for this platform. Nothing was sent.
    Unavailable,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealedAlertOutcome {
    Delivered,
    Gone,
    RateLimited,
    Unavailable(&'static str),
}

/// Wall clock and waiting, replaceable so retry tests never sleep.
pub trait Clock: Send + Sync {
    fn now(&self) -> u64;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        unix_now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

pub struct MailPushService {
    apns: Option<Arc<ApnsSender>>,
    fcm: Option<Arc<FcmSender>>,
    /// Set once Apple grants the notification-filtering entitlement: Gmail then alerts.
    gmail_filtering: bool,
    clock: Arc<dyn Clock>,
}

impl MailPushService {
    pub fn new(apns: Option<Arc<ApnsSender>>, fcm: Option<Arc<FcmSender>>) -> Self {
        Self {
            apns,
            fcm,
            gmail_filtering: false,
            clock: Arc::new(SystemClock),
        }
    }

    pub fn with_gmail_filtering(mut self, enabled: bool) -> Self {
        self.gmail_filtering = enabled;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Built from `FERRYX_APNS_*`, `FERRYX_FCM_SERVICE_ACCOUNT_FILE` and
    /// `FERRYX_MAIL_ALERT_GMAIL_FILTERING`. A broken provider configuration leaves that provider
    /// unavailable and is returned for the caller to log. Reads key files.
    pub fn from_env(client: reqwest::Client) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let apns = ApnsSender::from_env(client.clone())
            .unwrap_or_else(|error| {
                problems.push(error.to_string());
                None
            })
            .map(Arc::new);
        let fcm = FcmCredentials::from_env()
            .unwrap_or_else(|error| {
                problems.push(error.to_string());
                None
            })
            .map(|credentials| Arc::new(FcmSender::new(credentials, client)));
        let gmail_filtering = non_empty_env("FERRYX_MAIL_ALERT_GMAIL_FILTERING")
            .is_some_and(|value| matches!(value.trim(), "1" | "true"));
        (
            Self::new(apns, fcm).with_gmail_filtering(gmail_filtering),
            problems,
        )
    }

    pub fn is_configured(&self) -> bool {
        self.apns.is_some() || self.fcm.is_some()
    }

    /// Sends `signal`, retrying transient failures until it expires or `deadline` (Unix
    /// seconds) passes. `collapse_id` is the mailbox's APNs collapse ID, ignored for kinds that
    /// must not use it and by FCM.
    pub async fn deliver(
        &self,
        destination: Destination<'_>,
        signal: &MailSignal,
        collapse_id: Option<&str>,
        deadline: Option<u64>,
    ) -> DeliveryOutcome {
        let expires_at = self.clock.now().saturating_add(signal.expires_in_secs());
        let until = deadline.map_or(expires_at, |d| d.min(expires_at));
        let mut backoff = Duration::from_secs(1);
        let mut reauthenticated = false;
        loop {
            let now = self.clock.now();
            if now >= until {
                return DeliveryOutcome::Failed("the signal expired before delivery".into());
            }
            let attempt = match destination {
                Destination::Apns { environment, token } => {
                    let Some(apns) = &self.apns else {
                        return DeliveryOutcome::Unavailable;
                    };
                    let request =
                        signal.apns_request(collapse_id, self.gmail_filtering, expires_at);
                    apns.attempt(environment, token, &request).await
                }
                Destination::Fcm { token } => {
                    let Some(fcm) = &self.fcm else {
                        return DeliveryOutcome::Unavailable;
                    };
                    let message = signal.fcm_message(token, expires_at - now);
                    fcm.attempt(&message).await
                }
            };
            match attempt {
                Attempt::Delivered => return DeliveryOutcome::Delivered,
                Attempt::Gone => return DeliveryOutcome::Gone,
                Attempt::Failed(message) => return DeliveryOutcome::Failed(message),
                // One immediate retry with a fresh token; a second refusal is a real failure.
                Attempt::Reauthenticate(message) => {
                    if reauthenticated {
                        return DeliveryOutcome::Failed(message);
                    }
                    reauthenticated = true;
                }
                Attempt::Retry { after, message } => {
                    let delay = after.unwrap_or_default().max(backoff);
                    if self.clock.now().saturating_add(delay.as_secs()) >= until {
                        return DeliveryOutcome::Failed(message);
                    }
                    self.clock.sleep(delay).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// Sends one sealed agent alert without backoff sleeps (retrying at most once on an expired
    /// provider token). Never logs tokens or envelopes.
    pub async fn send_sealed_alert(
        &self,
        destination: Destination<'_>,
        envelope: &SealedMailEnvelope,
        urgent: bool,
    ) -> SealedAlertOutcome {
        let now = self.clock.now();
        let expires_at = now.saturating_add(SEALED_ALERT_TTL_SECS);
        let mut reauthenticated = false;
        loop {
            let attempt = match destination {
                Destination::Apns { environment, token } => {
                    let Some(apns) = &self.apns else {
                        return SealedAlertOutcome::Unavailable("APNS_UNCONFIGURED");
                    };
                    let request = envelope.apns_alert_request(urgent, expires_at);
                    apns.attempt(environment, token, &request).await
                }
                Destination::Fcm { token } => {
                    let Some(fcm) = &self.fcm else {
                        return SealedAlertOutcome::Unavailable("FCM_UNCONFIGURED");
                    };
                    let message = envelope.fcm_alert_message(token, urgent, SEALED_ALERT_TTL_SECS);
                    fcm.attempt(&message).await
                }
            };
            match attempt {
                Attempt::Delivered => return SealedAlertOutcome::Delivered,
                Attempt::Gone => return SealedAlertOutcome::Gone,
                Attempt::Reauthenticate(_) if !reauthenticated => {
                    reauthenticated = true;
                }
                Attempt::Retry { message, .. } if message.contains("answered 429") => {
                    return SealedAlertOutcome::RateLimited;
                }
                Attempt::Reauthenticate(_) | Attempt::Retry { .. } | Attempt::Failed(_) => {
                    return SealedAlertOutcome::Unavailable("PROVIDER_UNAVAILABLE");
                }
            }
        }
    }
}
