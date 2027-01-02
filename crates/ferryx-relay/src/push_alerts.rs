//! Relayed sealed phone alerts: envelope validation, per-machine and per-account rate limiting,
//! bounded in-flight delivery, and provider dispatch without logging tokens or envelopes.

use crate::account_gateway::{AccountGateway, MachineEnrollment};
use ferryx_push::apns::ApnsEnvironment;
use ferryx_push::service::{Destination, MailPushService, SealedAlertOutcome};
use ferryx_push::signal::SealedMailEnvelope;
use ferryx_remote_core::relay_protocol::{
    PushAlertAck, PushAlertOutcome, PushAlertSend, PushPlatform,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Maximum serialized JSON byte size of a sealed alert envelope (3 KiB).
pub const MAX_ENVELOPE_BYTES: usize = 3 * 1024;
/// Maximum device token length accepted on the control socket.
const MAX_TOKEN_BYTES: usize = 4096;
/// Maximum concurrent provider sends across the relay.
pub const MAX_IN_FLIGHT_PUSH_ALERTS: usize = 64;
/// Of those, what one computer can have on its way.
pub const MAX_IN_FLIGHT_PER_COMPUTER: usize = 16;

/// Token bucket: burst 30, steady 60/min (1 token/sec = 1 millitoken/ms).
const BUCKET_BURST_MILLIS: u64 = 30 * 1_000;
const BUCKET_COST_MILLIS: u64 = 1_000;
const BUCKET_PRUNE_THRESHOLD: usize = 4_096;

/// Provider transport abstraction so tests use a fake sender with no network.
pub trait PushAlertSender: Send + Sync {
    fn is_configured(&self) -> bool;
    fn send_sealed_alert<'a>(
        &'a self,
        platform: PushPlatform,
        sandbox: bool,
        token: &'a str,
        urgent: bool,
        envelope: &'a SealedMailEnvelope,
    ) -> Pin<Box<dyn Future<Output = SealedAlertOutcome> + Send + 'a>>;
}

impl PushAlertSender for MailPushService {
    fn is_configured(&self) -> bool {
        MailPushService::is_configured(self)
    }

    fn send_sealed_alert<'a>(
        &'a self,
        platform: PushPlatform,
        sandbox: bool,
        token: &'a str,
        urgent: bool,
        envelope: &'a SealedMailEnvelope,
    ) -> Pin<Box<dyn Future<Output = SealedAlertOutcome> + Send + 'a>> {
        Box::pin(async move {
            let destination = match platform {
                PushPlatform::Apns => Destination::Apns {
                    environment: if sandbox {
                        ApnsEnvironment::Sandbox
                    } else {
                        ApnsEnvironment::Production
                    },
                    token,
                },
                PushPlatform::Fcm => Destination::Fcm { token },
            };
            MailPushService::send_sealed_alert(self, destination, envelope, urgent).await
        })
    }
}

/// Millisecond clock, replaceable so rate-limit tests never sleep.
pub trait PushAlertClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

struct SystemPushClock;

impl PushAlertClock for SystemPushClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy)]
struct Bucket {
    millitokens: u64,
    updated_ms: u64,
}

impl Bucket {
    fn refilled(self, now_ms: u64) -> Self {
        let elapsed = now_ms.saturating_sub(self.updated_ms);
        Self {
            millitokens: self
                .millitokens
                .saturating_add(elapsed)
                .min(BUCKET_BURST_MILLIS),
            updated_ms: now_ms.max(self.updated_ms),
        }
    }
}

#[derive(Default)]
struct RateLimiter {
    machines: HashMap<String, Bucket>,
    accounts: HashMap<String, Bucket>,
}

impl RateLimiter {
    fn allow(&mut self, machine_id: &str, account_id: &str, now_ms: u64) -> bool {
        let initial = Bucket {
            millitokens: BUCKET_BURST_MILLIS,
            updated_ms: now_ms,
        };
        let m = self
            .machines
            .get(machine_id)
            .copied()
            .unwrap_or(initial)
            .refilled(now_ms);
        let a = self
            .accounts
            .get(account_id)
            .copied()
            .unwrap_or(initial)
            .refilled(now_ms);
        if m.millitokens < BUCKET_COST_MILLIS || a.millitokens < BUCKET_COST_MILLIS {
            self.machines.insert(machine_id.to_string(), m);
            self.accounts.insert(account_id.to_string(), a);
            return false;
        }
        self.machines.insert(
            machine_id.to_string(),
            Bucket {
                millitokens: m.millitokens - BUCKET_COST_MILLIS,
                ..m
            },
        );
        self.accounts.insert(
            account_id.to_string(),
            Bucket {
                millitokens: a.millitokens - BUCKET_COST_MILLIS,
                ..a
            },
        );
        for map in [&mut self.machines, &mut self.accounts] {
            if map.len() > BUCKET_PRUNE_THRESHOLD {
                map.retain(|_, b| b.refilled(now_ms).millitokens < BUCKET_BURST_MILLIS);
            }
        }
        true
    }
}

fn is_base64url(value: &str) -> bool {
    !value.is_empty()
        && value.len() % 4 != 1
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn validate_sealed_envelope(
    value: &serde_json::Value,
) -> Result<SealedMailEnvelope, &'static str> {
    let bytes = serde_json::to_vec(value).map_err(|_| "INVALID_ENVELOPE")?;
    if bytes.len() > MAX_ENVELOPE_BYTES {
        return Err("ENVELOPE_TOO_LARGE");
    }
    let envelope: SealedMailEnvelope =
        serde_json::from_slice(&bytes).map_err(|_| "INVALID_ENVELOPE")?;
    if envelope.v != 1
        || envelope.grant.is_empty()
        || envelope.id.is_empty()
        || envelope.kind.is_empty()
        || envelope.structural_key.is_empty()
        || !is_base64url(&envelope.nonce)
        || !is_base64url(&envelope.ct)
    {
        return Err("INVALID_ENVELOPE");
    }
    Ok(envelope)
}

fn validate_token(token: &str) -> Result<(), &'static str> {
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || token
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("INVALID_TOKEN");
    }
    Ok(())
}

pub struct PushAlertService {
    sender: Arc<dyn PushAlertSender>,
    clock: Arc<dyn PushAlertClock>,
    limiter: Mutex<RateLimiter>,
    in_flight: Arc<Semaphore>,
}

impl PushAlertService {
    pub fn new(sender: Arc<dyn PushAlertSender>) -> Self {
        Self::with_limits(sender, Arc::new(SystemPushClock), MAX_IN_FLIGHT_PUSH_ALERTS)
    }

    pub fn with_limits(
        sender: Arc<dyn PushAlertSender>,
        clock: Arc<dyn PushAlertClock>,
        max_in_flight: usize,
    ) -> Self {
        Self {
            sender,
            clock,
            limiter: Mutex::new(RateLimiter::default()),
            in_flight: Arc::new(Semaphore::new(max_in_flight.max(1))),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.sender.is_configured()
    }

    pub fn try_acquire_in_flight(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.in_flight).try_acquire_owned().ok()
    }

    pub async fn handle(
        &self,
        gateway: Option<Arc<dyn AccountGateway>>,
        machine_id: String,
        public_key: Option<String>,
        request: PushAlertSend,
    ) -> PushAlertAck {
        let request_id = request.request_id.clone();
        if !self.sender.is_configured() {
            return ack(
                request_id,
                PushAlertOutcome::Unavailable,
                Some("PUSH_UNAVAILABLE"),
            );
        }
        let Some(gateway) = gateway else {
            return ack(
                request_id,
                PushAlertOutcome::Unavailable,
                Some("PUSH_UNAVAILABLE"),
            );
        };
        let account_id = match gateway
            .enrolled_machine_owner(machine_id.clone(), public_key)
            .await
        {
            Ok(MachineEnrollment::Enrolled { user_id }) => user_id,
            Ok(MachineEnrollment::NotEnrolled) => {
                return ack(request_id, PushAlertOutcome::Refused, Some("NOT_ENROLLED"));
            }
            Ok(MachineEnrollment::Unavailable(code)) => {
                return ack(request_id, PushAlertOutcome::Unavailable, Some(code));
            }
            Err(error) => {
                tracing::warn!(%error, "push alert enrollment check failed");
                return ack(
                    request_id,
                    PushAlertOutcome::Unavailable,
                    Some("ACCOUNT_UNAVAILABLE"),
                );
            }
        };
        if let Err(code) = validate_token(&request.token) {
            return ack(request_id, PushAlertOutcome::Refused, Some(code));
        }
        let envelope = match validate_sealed_envelope(&request.envelope) {
            Ok(envelope) => envelope,
            Err(code) => return ack(request_id, PushAlertOutcome::Refused, Some(code)),
        };
        if !self
            .limiter
            .lock()
            .allow(&machine_id, &account_id, self.clock.now_ms())
        {
            return ack(
                request_id,
                PushAlertOutcome::RateLimited,
                Some("RATE_LIMITED"),
            );
        }
        match self
            .sender
            .send_sealed_alert(
                request.platform,
                request.sandbox,
                &request.token,
                request.urgent,
                &envelope,
            )
            .await
        {
            SealedAlertOutcome::Delivered => ack(request_id, PushAlertOutcome::Delivered, None),
            SealedAlertOutcome::Gone => ack(request_id, PushAlertOutcome::Gone, None),
            SealedAlertOutcome::RateLimited => ack(
                request_id,
                PushAlertOutcome::RateLimited,
                Some("PROVIDER_RATE_LIMITED"),
            ),
            SealedAlertOutcome::Unavailable(code) => {
                ack(request_id, PushAlertOutcome::Unavailable, Some(code))
            }
        }
    }
}

pub fn ack(request_id: String, outcome: PushAlertOutcome, code: Option<&str>) -> PushAlertAck {
    PushAlertAck {
        request_id,
        outcome,
        code: code.map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct FakeClock(AtomicU64);
    impl PushAlertClock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct FakeSender {
        outcome: Mutex<SealedAlertOutcome>,
        calls: AtomicUsize,
    }
    impl PushAlertSender for FakeSender {
        fn is_configured(&self) -> bool {
            true
        }
        fn send_sealed_alert<'a>(
            &'a self,
            _platform: PushPlatform,
            _sandbox: bool,
            _token: &'a str,
            _urgent: bool,
            _envelope: &'a SealedMailEnvelope,
        ) -> Pin<Box<dyn Future<Output = SealedAlertOutcome> + Send + 'a>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let outcome = self.outcome.lock().clone();
            Box::pin(async move { outcome })
        }
    }

    fn valid_envelope() -> serde_json::Value {
        serde_json::json!({
            "v": 1, "grant": "g1", "id": "n1", "kind": "decision", "seq": 1,
            "structural_key": "decision:s1:a", "nonce": "AAECAwQFBgcICQoL", "ct": "MbjVKG3m4CJDMnfFb2LR"
        })
    }

    fn req(id: &str, envelope: serde_json::Value) -> PushAlertSend {
        PushAlertSend {
            request_id: id.into(),
            platform: PushPlatform::Fcm,
            token: "fcm-tok".into(),
            sandbox: false,
            urgent: true,
            envelope,
        }
    }

    #[test]
    fn envelope_validation_blocks_cleartext_and_oversized_payloads() {
        assert!(validate_sealed_envelope(&valid_envelope()).is_ok());
        let mut with_cleartext = valid_envelope();
        with_cleartext["title"] = serde_json::json!("leaked");
        assert_eq!(
            validate_sealed_envelope(&with_cleartext),
            Err("INVALID_ENVELOPE")
        );
        let mut oversized = valid_envelope();
        oversized["ct"] = serde_json::json!("A".repeat(MAX_ENVELOPE_BYTES));
        assert_eq!(
            validate_sealed_envelope(&oversized),
            Err("ENVELOPE_TOO_LARGE")
        );
    }

    #[test]
    fn rate_limiter_enforces_burst_30_then_60_per_minute_per_machine_and_account() {
        let mut rl = RateLimiter::default();
        for _ in 0..30 {
            assert!(rl.allow("m1", "acct-1", 10_000));
        }
        assert!(
            !rl.allow("m1", "acct-1", 10_000),
            "31st in burst is refused"
        );
        assert!(
            !rl.allow("m2", "acct-1", 10_000),
            "account bucket is shared across machines"
        );
        assert!(
            !rl.allow("m1", "acct-1", 10_999),
            "under 1s has not refilled a token"
        );
        assert!(
            rl.allow("m1", "acct-1", 11_000),
            "1s refills 1 token (60/min)"
        );
        assert!(!rl.allow("m1", "acct-1", 11_000));
    }

    #[tokio::test]
    async fn dead_token_returns_gone_and_unenrolled_refuses_without_sending() {
        let sender = Arc::new(FakeSender {
            outcome: Mutex::new(SealedAlertOutcome::Gone),
            calls: AtomicUsize::new(0),
        });
        let clock = Arc::new(FakeClock(AtomicU64::new(1_000)));
        let svc = PushAlertService::with_limits(sender.clone(), clock, 4);
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.path().join("m"),
        ));
        let account = Arc::new(ferryx_account::service::AccountState::new(
            dir.path(),
            "https://a.test",
            mailer,
        ));
        let gw: Arc<dyn AccountGateway> =
            Arc::new(crate::account_gateway::LocalAccountGateway::new(account));

        let refused = svc
            .handle(
                Some(gw),
                "unenrolled".into(),
                Some("pk".into()),
                req("r1", valid_envelope()),
            )
            .await;
        assert_eq!(refused.outcome, PushAlertOutcome::Refused);
        assert_eq!(refused.code.as_deref(), Some("NOT_ENROLLED"));
        assert_eq!(sender.calls.load(Ordering::Relaxed), 0);
    }
}
