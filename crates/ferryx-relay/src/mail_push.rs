//! Mail signal delivery for the registry in `ferryx-account`: the registration challenge sender
//! and the service the webhook, pulse and watcher paths call.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ferryx_account::mail_alerts::storage::{
    decrypt_device_push_token_for_delivery, delete_gone_push_token, mailbox_delivery_target,
    ApnsEnvironment, PushPlatform,
};
use ferryx_account::mail_alerts::{MailAlertChallengeSender, MailAlertSendError};
use ferryx_account::service::{AccountState, ApiError};
use ferryx_account::store::now_secs;
use ferryx_push::apns::ApnsEnvironment as PushEnvironment;
use ferryx_push::service::{DeliveryOutcome, Destination, MailPushService};
use ferryx_push::signal::MailSignal;

/// A phone waits for its registration request, so the challenge is not retried for its full life.
const CHALLENGE_DEADLINE_SECS: u64 = 20;
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Names the alert disable switch: while that file exists this relay sends no mail signal and no
/// registration challenge.
const DISABLE_FILE_ENV: &str = "FERRYX_MAIL_ALERTS_DISABLE_FILE";

/// The alert disable switch. It is read before every send, so it works without a restart.
#[derive(Clone, Default)]
struct AlertSwitch {
    file: Option<PathBuf>,
    /// What the last read saw, for the metrics.
    seen_off: Arc<AtomicBool>,
}

impl AlertSwitch {
    async fn is_off(&self) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        // A switch that cannot be read counts as set: it is only ever used to stop.
        let off = tokio::fs::try_exists(file).await.unwrap_or(true);
        self.seen_off.store(off, Ordering::Relaxed);
        off
    }
}

/// Counts since the process started. No device, mailbox or token is part of them.
#[derive(Default)]
struct SignalStats {
    delivered: AtomicU64,
    gone: AtomicU64,
    unavailable: AtomicU64,
    failed: AtomicU64,
    delivered_micros: AtomicU64,
}

#[derive(Debug)]
pub enum MailSignalError {
    /// The registry or this platform's push credentials are not configured. Nothing was sent.
    Unavailable,
    /// The provider reported the token dead; the device has been deleted.
    Gone,
    Failed(String),
    Registry(ApiError),
}

fn destination<'a>(
    platform: PushPlatform,
    apns_env: Option<ApnsEnvironment>,
    token: &'a str,
) -> Destination<'a> {
    match platform {
        PushPlatform::Apns => Destination::Apns {
            environment: match apns_env {
                Some(ApnsEnvironment::Sandbox) => PushEnvironment::Sandbox,
                Some(ApnsEnvironment::Production) | None => PushEnvironment::Production,
            },
            token,
        },
        PushPlatform::Fcm => Destination::Fcm { token },
    }
}

async fn registry<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, MailSignalError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| MailSignalError::Failed(format!("registry task failed: {error}")))?
        .map_err(MailSignalError::Registry)
}

/// Sends signals to registered phones. A `Ok(())` means APNs or FCM accepted the message.
#[derive(Clone)]
pub struct MailSignals {
    account: Arc<AccountState>,
    push: Arc<MailPushService>,
    switch: AlertSwitch,
    stats: Arc<SignalStats>,
}

impl MailSignals {
    pub fn new(account: Arc<AccountState>, push: Arc<MailPushService>) -> Self {
        Self {
            account,
            push,
            switch: AlertSwitch::default(),
            stats: Arc::default(),
        }
    }

    /// The signal counts in the Prometheus text format.
    pub fn metrics_text(&self) -> String {
        let stats = &self.stats;
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let mut lines = vec![
            "# HELP ferryx_relay_mail_signals_total Mail signals by how the send ended."
                .to_string(),
            "# TYPE ferryx_relay_mail_signals_total counter".to_string(),
        ];
        for (outcome, counter) in [
            ("delivered", &stats.delivered),
            ("gone", &stats.gone),
            ("unavailable", &stats.unavailable),
            ("failed", &stats.failed),
        ] {
            lines.push(format!(
                "ferryx_relay_mail_signals_total{{outcome=\"{outcome}\"}} {}",
                count(counter)
            ));
        }
        lines.push(
            "# HELP ferryx_relay_mail_delivered_seconds_total Time spent on delivered signals."
                .to_string(),
        );
        lines.push("# TYPE ferryx_relay_mail_delivered_seconds_total counter".to_string());
        lines.push(format!(
            "ferryx_relay_mail_delivered_seconds_total {:.6}",
            count(&stats.delivered_micros) as f64 / 1_000_000.0
        ));
        lines.push(
            "# HELP ferryx_relay_mail_alerts_disabled 1 when the last send found the switch set."
                .to_string(),
        );
        lines.push("# TYPE ferryx_relay_mail_alerts_disabled gauge".to_string());
        lines.push(format!(
            "ferryx_relay_mail_alerts_disabled {}",
            u8::from(self.switch.seen_off.load(Ordering::Relaxed))
        ));
        lines.join("\n") + "\n"
    }

    /// The registry these signals read.
    pub(crate) fn data_dir(&self) -> std::path::PathBuf {
        self.account.data_dir.clone()
    }

    /// Signals the device that owns `mailbox_handle`, under that mailbox's collapse ID.
    /// Retries until the signal expires or `deadline` (Unix seconds).
    pub async fn send_to_mailbox(
        &self,
        mailbox_handle: &str,
        signal: &MailSignal,
        deadline: Option<u64>,
    ) -> Result<(), MailSignalError> {
        let dir = self.account.data_dir.clone();
        let handle = mailbox_handle.to_string();
        let (device_id, collapse_id) =
            registry(move || mailbox_delivery_target(&dir, &handle)).await?;
        self.send(&device_id, signal, collapse_id.as_deref(), deadline)
            .await
    }

    /// Signals one device with a kind that belongs to no mailbox (pulse, attention, sealed).
    pub async fn send_to_device(
        &self,
        device_id: &str,
        signal: &MailSignal,
        deadline: Option<u64>,
    ) -> Result<(), MailSignalError> {
        self.send(device_id, signal, None, deadline).await
    }

    async fn send(
        &self,
        device_id: &str,
        signal: &MailSignal,
        collapse_id: Option<&str>,
        deadline: Option<u64>,
    ) -> Result<(), MailSignalError> {
        let started = Instant::now();
        let result = if self.switch.is_off().await {
            Err(MailSignalError::Unavailable)
        } else {
            self.deliver(device_id, signal, collapse_id, deadline).await
        };
        let counter = match &result {
            Ok(()) => {
                let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.stats
                    .delivered_micros
                    .fetch_add(micros, Ordering::Relaxed);
                &self.stats.delivered
            }
            Err(MailSignalError::Gone) => &self.stats.gone,
            Err(MailSignalError::Unavailable) => &self.stats.unavailable,
            Err(MailSignalError::Failed(_) | MailSignalError::Registry(_)) => &self.stats.failed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        result
    }

    async fn deliver(
        &self,
        device_id: &str,
        signal: &MailSignal,
        collapse_id: Option<&str>,
        deadline: Option<u64>,
    ) -> Result<(), MailSignalError> {
        let token_key = self
            .account
            .mail_alerts
            .config
            .lock()
            .as_ref()
            .map(|config| config.token_encryption_key)
            .ok_or(MailSignalError::Unavailable)?;
        let dir = self.account.data_dir.clone();
        let id = device_id.to_string();
        let (platform, apns_env, token) =
            registry(move || decrypt_device_push_token_for_delivery(&dir, &token_key, &id)).await?;
        let outcome = self
            .push
            .deliver(
                destination(platform, apns_env, &token),
                signal,
                collapse_id,
                deadline,
            )
            .await;
        match outcome {
            DeliveryOutcome::Delivered => Ok(()),
            DeliveryOutcome::Unavailable => Err(MailSignalError::Unavailable),
            DeliveryOutcome::Failed(message) => Err(MailSignalError::Failed(message)),
            DeliveryOutcome::Gone => {
                let dir = self.account.data_dir.clone();
                registry(move || {
                    delete_gone_push_token(&dir, &token_key, platform, &token, now_secs())
                })
                .await?;
                Err(MailSignalError::Gone)
            }
        }
    }
}

struct ChallengeSender {
    push: Arc<MailPushService>,
    switch: AlertSwitch,
}

impl MailAlertChallengeSender for ChallengeSender {
    fn switched_off(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(self.switch.is_off())
    }

    fn send_challenge<'a>(
        &'a self,
        platform: PushPlatform,
        apns_env: Option<ApnsEnvironment>,
        push_token: &'a str,
        nonce: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MailAlertSendError>> + Send + 'a>> {
        Box::pin(async move {
            if self.switch.is_off().await {
                return Err(MailAlertSendError::Unavailable(
                    "mail alerts are switched off".into(),
                ));
            }
            let signal = MailSignal::RegistrationNonce {
                nonce: nonce.to_string(),
            };
            let deadline = now_secs().saturating_add(CHALLENGE_DEADLINE_SECS);
            let outcome = self
                .push
                .deliver(
                    destination(platform, apns_env, push_token),
                    &signal,
                    None,
                    Some(deadline),
                )
                .await;
            match outcome {
                DeliveryOutcome::Delivered => Ok(()),
                DeliveryOutcome::Gone => Err(MailAlertSendError::PushTokenGone),
                DeliveryOutcome::Unavailable => Err(MailAlertSendError::Unavailable(
                    "no push credentials for this platform".into(),
                )),
                DeliveryOutcome::Failed(message) => {
                    tracing::warn!("mail alert challenge was not delivered: {message}");
                    Err(MailAlertSendError::Failed(message))
                }
            }
        })
    }
}

/// Installs `push` as the registry's challenge sender and returns the signal service. Without
/// any provider credentials no sender is installed, so registration answers unavailable.
/// While `disable_file` exists neither sends anything.
pub fn install(
    account: &Arc<AccountState>,
    push: Arc<MailPushService>,
    disable_file: Option<PathBuf>,
) -> Option<MailSignals> {
    if !push.is_configured() {
        account.mail_alerts.set_sender(None);
        return None;
    }
    account
        .mail_alerts
        .set_sender(Some(Arc::new(ChallengeSender {
            push: push.clone(),
            switch: AlertSwitch {
                file: disable_file.clone(),
                ..AlertSwitch::default()
            },
        })));
    let mut signals = MailSignals::new(account.clone(), push);
    signals.switch.file = disable_file;
    Some(signals)
}

/// [`install`] with the providers configured in the environment. Reads key files.
pub fn install_from_env(account: &Arc<AccountState>) -> Option<MailSignals> {
    let client = match reqwest::Client::builder()
        .timeout(SEND_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("mail alert push disabled: {error}");
            return None;
        }
    };
    let (push, problems) = MailPushService::from_env(client);
    for problem in problems {
        tracing::warn!("mail alert push: {problem}");
    }
    let disable_file = std::env::var_os(DISABLE_FILE_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    install(account, Arc::new(push), disable_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_account::mail_alerts::auth::VerifiedSignature;
    use ferryx_account::mail_alerts::storage::{
        confirm_device_challenge, create_mailbox, list_pending_watcher_deletions,
        register_device_challenge, CreateMailboxInput,
    };
    use ferryx_account::mail_alerts::MailAlertConfig;
    use ferryx_push::apns::{ApnsCredentials, ApnsSender};

    const KEY: [u8; 32] = [0x11; 32];

    fn account(dir: &std::path::Path) -> Arc<AccountState> {
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.join("mail"),
        ));
        let account = Arc::new(AccountState::new(
            dir,
            "https://account.example.test",
            mailer,
        ));
        account.mail_alerts.set_config(Some(MailAlertConfig {
            token_encryption_key: KEY,
            gmail_hmac_key: [0x22; 32],
            google_allowed_audiences: Vec::new(),
        }));
        account
    }

    #[tokio::test]
    async fn without_credentials_no_sender_is_installed_and_nothing_is_reported_sent() {
        let dir = tempfile::tempdir().unwrap();
        let account = account(dir.path());
        let push = Arc::new(MailPushService::new(None, None));
        assert!(install(&account, push.clone(), None).is_none());
        assert!(account.mail_alerts.sender.lock().is_none());

        let now = now_secs();
        register_device_challenge(
            dir.path(),
            &KEY,
            "dev-1",
            &[9; 32],
            PushPlatform::Fcm,
            "fcm-token",
            None,
            "nonce",
            now,
        )
        .unwrap();
        confirm_device_challenge(dir.path(), "dev-1", "nonce", now).unwrap();
        let result = MailSignals::new(account, push)
            .send_to_device("dev-1", &MailSignal::RefreshPulse, None)
            .await;
        assert!(matches!(result, Err(MailSignalError::Unavailable)));
    }

    #[tokio::test]
    async fn the_disable_switch_stops_signals_and_registration_until_it_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let account = account(dir.path());
        // A token that is not hex is reported gone without a request leaving the process, so
        // "gone" here means the send was attempted.
        let apns = ApnsSender::new(
            ApnsCredentials::for_test(String::new(), "HLC2K69Y8G", "5DUM8WPB4C"),
            "com.ferryx.mobile".into(),
            reqwest::Client::new(),
        );
        let push = Arc::new(MailPushService::new(Some(Arc::new(apns)), None));
        let switch = dir.path().join("alerts-off");
        std::fs::write(&switch, b"").unwrap();
        let signals = install(&account, push, Some(switch.clone())).unwrap();

        let now = now_secs();
        register_device_challenge(
            dir.path(),
            &KEY,
            "dev-1",
            &[9; 32],
            PushPlatform::Apns,
            "dead-token",
            Some(ApnsEnvironment::Sandbox),
            "nonce",
            now,
        )
        .unwrap();
        confirm_device_challenge(dir.path(), "dev-1", "nonce", now).unwrap();

        let stopped = signals
            .send_to_device("dev-1", &MailSignal::RefreshPulse, None)
            .await;
        assert!(matches!(stopped, Err(MailSignalError::Unavailable)));
        let sender = account.mail_alerts.sender.lock().clone().unwrap();
        let challenge = sender
            .send_challenge(
                PushPlatform::Apns,
                Some(ApnsEnvironment::Sandbox),
                "dead-token",
                "nonce",
            )
            .await;
        assert!(matches!(challenge, Err(MailAlertSendError::Unavailable(_))));
        assert!(sender.switched_off().await, "a check-in reports the switch");
        let metrics = signals.metrics_text();
        assert!(
            metrics.contains("ferryx_relay_mail_alerts_disabled 1"),
            "{metrics}"
        );

        std::fs::remove_file(&switch).unwrap();
        let resumed = signals
            .send_to_device("dev-1", &MailSignal::RefreshPulse, None)
            .await;
        assert!(matches!(resumed, Err(MailSignalError::Gone)), "{resumed:?}");
        assert!(!sender.switched_off().await);
        let metrics = signals.metrics_text();
        for line in [
            "ferryx_relay_mail_signals_total{outcome=\"unavailable\"} 1",
            "ferryx_relay_mail_signals_total{outcome=\"gone\"} 1",
            "ferryx_relay_mail_alerts_disabled 0",
        ] {
            assert!(metrics.lines().any(|l| l == line), "{line}\n{metrics}");
        }
        assert!(!metrics.contains("dev-1") && !metrics.contains("dead-token"));
    }

    #[tokio::test]
    async fn a_gone_token_deletes_the_device_and_queues_its_watcher_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let account = account(dir.path());
        // A token that is not hex is reported gone before any request leaves the process.
        let apns = ApnsSender::new(
            ApnsCredentials::for_test(String::new(), "HLC2K69Y8G", "5DUM8WPB4C"),
            "com.ferryx.mobile".into(),
            reqwest::Client::new(),
        );
        let push = Arc::new(MailPushService::new(Some(Arc::new(apns)), None));

        let now = now_secs();
        register_device_challenge(
            dir.path(),
            &KEY,
            "dev-1",
            &[9; 32],
            PushPlatform::Apns,
            "dead-token",
            Some(ApnsEnvironment::Sandbox),
            "nonce",
            now,
        )
        .unwrap();
        confirm_device_challenge(dir.path(), "dev-1", "nonce", now).unwrap();
        let mailbox = create_mailbox(
            dir.path(),
            &VerifiedSignature {
                public_key: [9; 32],
                device_id: "dev-1".into(),
                timestamp: now,
                nonce: "request-1".into(),
            },
            CreateMailboxInput {
                provider: "imap".into(),
                collapse_id: "9f8e7d6c5b4a39281706f5e4d3c2b1a0".into(),
                gmail_address_hmac: None,
                client_state_hash: None,
                watcher_capability_hash: Some([3; 32]),
                provider_subscription_id: None,
                expires_at: None,
                pulse_flag: false,
            },
            now,
        )
        .unwrap();

        let signals = MailSignals::new(account, push);
        let signal = MailSignal::WatchedArrived {
            mailbox: mailbox.mailbox_handle.clone(),
        };
        let result = signals
            .send_to_mailbox(&mailbox.mailbox_handle, &signal, None)
            .await;
        assert!(matches!(result, Err(MailSignalError::Gone)), "{result:?}");
        let pending = list_pending_watcher_deletions(dir.path()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].mailbox_handle, mailbox.mailbox_handle);
        let again = signals
            .send_to_device("dev-1", &MailSignal::RefreshPulse, None)
            .await;
        assert!(
            matches!(again, Err(MailSignalError::Registry(_))),
            "{again:?}"
        );
    }
}
