pub mod auth;
pub mod crypto;
pub mod google;
pub mod host_watch;
pub mod routes;
pub mod schedule;
pub mod storage;
pub mod watch;
pub mod webhook_storage;

#[cfg(test)]
mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use parking_lot::Mutex;

use auth::RateLimiter;
use google::GoogleKeyCache;
use storage::{ApnsEnvironment, PushPlatform};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailAlertSendError {
    Unavailable(String),
    PushTokenGone,
    Failed(String),
}

pub trait MailAlertChallengeSender: Send + Sync {
    fn send_challenge<'a>(
        &'a self,
        platform: PushPlatform,
        apns_env: Option<ApnsEnvironment>,
        push_token: &'a str,
        nonce: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MailAlertSendError>> + Send + 'a>>;

    /// Whether the operator switched sending off. A check-in tells the phone.
    fn switched_off(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { false })
    }
}

#[derive(Clone)]
pub struct MailAlertConfig {
    pub token_encryption_key: [u8; 32],
    pub gmail_hmac_key: [u8; 32],
    pub google_allowed_audiences: Vec<String>,
}

impl MailAlertConfig {
    pub fn from_env() -> Option<Self> {
        let token_key_raw = std::env::var("FERRYX_MAIL_ALERT_TOKEN_KEY").ok()?;
        let hmac_key_raw = std::env::var("FERRYX_MAIL_ALERT_HMAC_KEY").ok()?;
        let (Some(token_encryption_key), Some(gmail_hmac_key)) = (
            decode_32_byte_key(&token_key_raw),
            decode_32_byte_key(&hmac_key_raw),
        ) else {
            tracing::warn!("mail alert registry disabled: a configured key is not 32 bytes");
            return None;
        };
        let google_allowed_audiences = std::env::var("FERRYX_MAIL_ALERT_GOOGLE_AUDIENCES")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        Some(Self {
            token_encryption_key,
            gmail_hmac_key,
            google_allowed_audiences,
        })
    }
}

fn decode_32_byte_key(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16).ok()?;
        }
        return Some(out);
    }
    let decoded = BASE64.decode(trimmed).ok()?;
    decoded.try_into().ok()
}

pub struct MailAlertState {
    pub config: Mutex<Option<MailAlertConfig>>,
    pub sender: Mutex<Option<Arc<dyn MailAlertChallengeSender>>>,
    pub rate_limiter: RateLimiter,
    pub google_keys: GoogleKeyCache,
}

impl MailAlertState {
    pub fn from_env() -> Self {
        Self {
            config: Mutex::new(MailAlertConfig::from_env()),
            sender: Mutex::new(None),
            rate_limiter: RateLimiter::new(Duration::from_secs(60), 120, 60),
            google_keys: GoogleKeyCache::default(),
        }
    }

    pub fn set_config(&self, config: Option<MailAlertConfig>) {
        *self.config.lock() = config;
    }

    pub fn set_sender(&self, sender: Option<Arc<dyn MailAlertChallengeSender>>) {
        *self.sender.lock() = sender;
    }
}

const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Deletes devices that have not checked in for 60 days. Never start this on a read-only standby.
pub fn spawn_expiry_sweeper(data_dir: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
    ferryx_foundation::task::spawn(async move {
        let mut tick = tokio::time::interval(EXPIRY_SWEEP_INTERVAL);
        loop {
            tick.tick().await;
            let dir = data_dir.clone();
            if let Err(error) = crate::service::run_account_blocking(move || {
                storage::prune_expired_devices(&dir, crate::store::now_secs())
            })
            .await
            {
                tracing::warn!(code = error.code, "mail alert expiry sweep failed");
            }
        }
    })
}
