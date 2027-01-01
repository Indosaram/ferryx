//! Push registration and the background hooks. Every signal, periodic run and dropped-message
//! report enters through [`Router::dispatch`], which hands a signal to the handler registered
//! for its kind and ignores unknown kinds.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

use serde_json::{Map, Value};

use crate::mail::alerts;
use crate::mail::commands::{MailAccess, MailCommandError, MailHost};
use crate::mail::keystore::MailPlatform;

#[cfg(target_os = "android")]
pub(crate) mod android;
pub mod hook;
#[cfg(target_os = "ios")]
pub mod ios;
pub mod registration;
pub mod signal;
pub mod sync;

use hook::HookOutcome;
use registration::PushEnableResult;
use signal::{MailSignal, SignalKind, SubscriptionAction};

/// The `BGAppRefreshTask` identifier, listed in Info.plist by `scripts/ios-patches.mjs`.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub const REFRESH_TASK_ID: &str = "com.ferryx.mobile.refresh";

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub enum Trigger {
    Signal(Map<String, Value>),
    /// The OS periodic run.
    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    Periodic,
    /// FCM dropped pending messages, so any account may have changed.
    #[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
    DeletedMessages,
}

pub trait Syncer: Send + Sync {
    /// Brings every account up to date, returning by `deadline`. Blocking.
    fn sync_all(&self, deadline: Instant) -> HookOutcome;

    /// Runs `work` with the platform of this process; the default has none.
    fn with_platform(&self, _work: &mut dyn FnMut(&dyn MailPlatform)) {}

    /// [`Self::sync_all`] for a watched mailbox; also whether `account_id` itself was synced.
    fn sync_watched(&self, _account_id: Option<&str>, deadline: Instant) -> (HookOutcome, bool) {
        let outcome = self.sync_all(deadline);
        let failed = matches!(outcome, HookOutcome::Failed | HookOutcome::TimedOut);
        (outcome, !failed)
    }

    /// Says mail arrived without naming it, where the platform does not already (Android).
    fn post_fallback(&self, _account_id: &str) {}
}

pub type Handler = Arc<dyn Fn(&MailSignal, &dyn Syncer, Instant) -> HookOutcome + Send + Sync>;

pub(crate) struct Router {
    handlers: RwLock<HashMap<SignalKind, Handler>>,
}

/// The signal fields of an APNs `userInfo`; `None` when it is not a relay signal.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn fields_from_apns(user_info: &Value) -> Option<Map<String, Value>> {
    let mut fields = user_info.get("ferryx")?.as_object()?.clone();
    fields.get("kind")?;
    if let Some(envelope) = user_info.get("envelope") {
        fields.insert("envelope".into(), envelope.clone());
    }
    Some(fields)
}

#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
impl Router {
    /// Arrivals, pulses and resyncs sync; the other kinds wait for a registered handler.
    pub fn new() -> Self {
        let sync: Handler = Arc::new(
            |signal: &MailSignal, syncer: &dyn Syncer, deadline: Instant| match signal {
                MailSignal::SubscriptionAction { action, .. }
                    if !matches!(action, SubscriptionAction::Resync { .. }) =>
                {
                    HookOutcome::Ignored
                }
                _ => syncer.sync_all(deadline),
            },
        );
        let handlers = [
            SignalKind::GmailChanged,
            SignalKind::OutlookArrived,
            SignalKind::WatchedArrived,
            SignalKind::RefreshPulse,
            SignalKind::SubscriptionAction,
        ]
        .into_iter()
        .map(|kind| (kind, Arc::clone(&sync)))
        .collect();
        Self {
            handlers: RwLock::new(handlers),
        }
    }

    /// Replaces the handler of `kind`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn register(&self, kind: SignalKind, handler: Handler) {
        self.handlers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(kind, handler);
    }

    pub fn dispatch(
        &self,
        trigger: &Trigger,
        syncer: &dyn Syncer,
        deadline: Instant,
    ) -> HookOutcome {
        let fields = match trigger {
            Trigger::Signal(fields) => fields,
            Trigger::Periodic | Trigger::DeletedMessages => {
                let outcome = syncer.sync_all(deadline);
                syncer.with_platform(&mut |platform| alerts::after_hook(platform, None, deadline));
                return outcome;
            }
        };
        let Some(signal) = MailSignal::parse(fields) else {
            return HookOutcome::Ignored;
        };
        // Cloned out so a handler may register another one.
        let handler = self
            .handlers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&signal.kind())
            .cloned();
        let outcome = handler.map_or(HookOutcome::Ignored, |handler| {
            handler(&signal, syncer, deadline)
        });
        syncer.with_platform(&mut |platform| alerts::after_hook(platform, Some(&signal), deadline));
        outcome
    }
}

/// The router every hook of this process uses; later alert work registers here.
#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
pub(crate) fn router() -> &'static Router {
    static ROUTER: OnceLock<Router> = OnceLock::new();
    ROUTER.get_or_init(|| {
        let router = Router::new();
        alerts::register_handlers(&router);
        router
    })
}

static APP: OnceLock<Arc<MailHost>> = OnceLock::new();

/// Called by the running app, so hooks share its mail host.
pub fn attach_app(mail: Arc<MailHost>) {
    // Set once per process.
    let _ = APP.set(mail);
}

pub(crate) fn attached_app() -> Option<Arc<MailHost>> {
    APP.get().map(Arc::clone)
}

impl MailAccess {
    /// The "mail alerts" tap: asks for permission and obtains the push token.
    pub async fn enable_push(&self) -> Result<PushEnableResult, MailCommandError> {
        let mail = self.host();
        let result = request_push(mail)
            .await
            .map_err(|error| MailCommandError::new("MAIL_PUSH_UNAVAILABLE", error))?;
        // Registration runs on its own; its failure shows in the alert settings
        // ([`MailAccess::alert_overview`]).
        if result.granted {
            if let Ok(platform) = mail.platform() {
                alerts::spawn_enable(platform);
            }
        }
        Ok(result)
    }
}

/// The prompt and the APNs registration need the app's notification delegate.
#[cfg(target_os = "ios")]
async fn request_push(mail: &MailHost) -> Result<PushEnableResult, String> {
    let shell = mail
        .shell()
        .ok_or_else(|| "only the running app asks for the push permission".to_string())?;
    shell.enable_push().await.map_err(|error| error.to_string())
}

#[cfg(target_os = "android")]
async fn request_push(_: &MailHost) -> Result<PushEnableResult, String> {
    crate::runtime::spawn_blocking(android::enable)
        .await
        .map_err(|error| error.to_string())?
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
async fn request_push(_: &MailHost) -> Result<PushEnableResult, String> {
    Err("only iOS and Android receive mail pushes".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counting(AtomicUsize);

    impl Syncer for Counting {
        fn sync_all(&self, _: Instant) -> HookOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            HookOutcome::Synced { inserted: 0 }
        }
    }

    fn signal(fields: Value) -> Trigger {
        Trigger::Signal(fields.as_object().expect("object").clone())
    }

    #[test]
    fn sync_signals_periodic_runs_and_dropped_messages_sync() {
        let router = Router::new();
        let syncer = Counting::default();
        for trigger in [
            signal(serde_json::json!({ "kind": "refresh-pulse" })),
            signal(serde_json::json!({ "kind": "watched-arrived", "mailbox": "m" })),
            Trigger::Periodic,
            Trigger::DeletedMessages,
        ] {
            assert_eq!(
                router.dispatch(&trigger, &syncer, Instant::now()),
                HookOutcome::Synced { inserted: 0 }
            );
        }
        assert_eq!(syncer.0.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn unknown_and_unhandled_kinds_are_ignored_until_registered() {
        let router = Router::new();
        let syncer = Counting::default();
        let nonce = signal(serde_json::json!({ "kind": "registration-nonce", "nonce": "n" }));
        for trigger in [
            nonce.clone(),
            signal(serde_json::json!({ "kind": "future-kind" })),
            signal(serde_json::json!(
                { "kind": "subscription-action", "mailbox": "m", "action": "recreate" }
            )),
        ] {
            assert_eq!(
                router.dispatch(&trigger, &syncer, Instant::now()),
                HookOutcome::Ignored
            );
        }
        router.register(
            SignalKind::RegistrationNonce,
            Arc::new(|_: &MailSignal, _: &dyn Syncer, _: Instant| HookOutcome::LeftToWorkers),
        );
        assert_eq!(
            router.dispatch(&nonce, &syncer, Instant::now()),
            HookOutcome::LeftToWorkers
        );
        assert_eq!(syncer.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_agent_push_is_not_a_relay_signal() {
        let agent = serde_json::json!({ "aps": {}, "envelope": { "v": 1, "kind": "clear" } });
        assert_eq!(fields_from_apns(&agent), None);
    }
}
