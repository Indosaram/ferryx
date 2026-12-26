//! The provider watches of the accounts whose new-mail alerts are on: the Gmail `users.watch` and
//! the Graph Inbox subscription behind each relay mailbox. The phone creates, renews,
//! reauthorizes, recreates and removes them with its own tokens; the relay gets none.
//!
//! All operations block on the keystore, the disk and the network.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ferryx_mail::account::{self, ImapAuth, GRAPH_MAIL_ALERTS};
use ferryx_mail::watch::{
    gmail_due, outlook_plan, Callback, Endpoints, Plan, Providers, Subscription, Trigger,
    WatchError,
};
use ferryx_mail::host;
use serde::{Deserialize, Serialize};

use super::{
    client, gate, storage, Alerts, AlertsError, MailboxSettings, NewMailbox, Relay,
};
use crate::mail::commands::{blocking, MailCommandError, MailHost};
use crate::mail::keystore::{self, MailPlatform};
use crate::push::signal::{MailSignal, SubscriptionAction};

/// `projects/<project>/topics/<topic>`, a deployment setting.
const GMAIL_TOPIC: Option<&str> = option_env!("FERRYX_MAIL_GMAIL_TOPIC");
/// How long removing an account waits for its provider.
const REMOVAL_BUDGET: Duration = Duration::from_secs(10);

/// One change of the watch file at a time. Taken before the registry gate, never under it.
static WATCH_GATE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Gmail,
    Outlook,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WatchFailure {
    /// A build setting is missing.
    Unconfigured(&'static str),
    UnsupportedAccount,
    /// The relay needs a Google ID token, which only a foreground sign-in gives.
    NeedsGoogleSignIn,
    Token(&'static str),
    Provider(WatchError),
    Alerts(AlertsError),
}

impl WatchFailure {
    /// Stable code for the UI.
    pub fn code(&self) -> String {
        match self {
            Self::Unconfigured(_) => "MAIL_WATCH_UNCONFIGURED".to_string(),
            Self::UnsupportedAccount => "MAIL_WATCH_UNSUPPORTED".to_string(),
            Self::NeedsGoogleSignIn => "MAIL_WATCH_GOOGLE_SIGN_IN".to_string(),
            Self::Token(code) => (*code).to_string(),
            Self::Provider(WatchError::LoginRevoked) => "MAIL_WATCH_LOGIN_REVOKED".to_string(),
            Self::Provider(WatchError::Forbidden) => "MAIL_WATCH_FORBIDDEN".to_string(),
            Self::Provider(WatchError::Duplicate) => "MAIL_WATCH_OTHER_DEVICE".to_string(),
            Self::Provider(_) => "MAIL_WATCH_PROVIDER".to_string(),
            Self::Alerts(error) => error.code(),
        }
    }
}

impl std::fmt::Display for WatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfigured(name) => write!(f, "{}: {name} is not set", self.code()),
            Self::Provider(error) => write!(f, "{}: {error}", self.code()),
            _ => f.write_str(&self.code()),
        }
    }
}

impl From<AlertsError> for WatchFailure {
    fn from(error: AlertsError) -> Self {
        Self::Alerts(error)
    }
}

impl From<WatchError> for WatchFailure {
    fn from(error: WatchError) -> Self {
        Self::Provider(error)
    }
}

/// Graph allows one subscription per `changeType` and resource, so only one installation watches
/// an Outlook Inbox. Signing in again cannot change that; every later run tries again and takes
/// over once the other subscription is gone. Until then this phone finds mail on its periodic sync.
fn held_elsewhere(failure: &WatchFailure) -> bool {
    matches!(failure, WatchFailure::Provider(WatchError::Duplicate))
}

/// The accounts of the mail store, as far as watching needs them.
pub trait MailAccounts {
    fn provider(&self, account_id: &str) -> Result<Provider, WatchFailure>;
    fn token(&self, account_id: &str, provider: Provider) -> Result<String, WatchFailure>;
}

/// The open mail store.
struct StoreAccounts;

impl MailAccounts for StoreAccounts {
    fn provider(&self, account_id: &str) -> Result<Provider, WatchFailure> {
        let unavailable = || WatchFailure::Token("MAIL_UNAVAILABLE");
        let ctx = ferryx_mail::state::ctx().map_err(|_| unavailable())?;
        let conn = ctx.pool.get().map_err(|_| unavailable())?;
        let account = account::load_account(&conn, account_id).map_err(|_| unavailable())?;
        match account.auth_type.as_str() {
            "oauth2_gmail" => Ok(Provider::Gmail),
            "oauth2_outlook" => Ok(Provider::Outlook),
            _ => Err(WatchFailure::UnsupportedAccount),
        }
    }

    fn token(&self, account_id: &str, provider: Provider) -> Result<String, WatchFailure> {
        const UNAVAILABLE: &str = "MAIL_TOKEN_UNAVAILABLE";
        let ctx =
            ferryx_mail::state::ctx().map_err(|_| WatchFailure::Token("MAIL_UNAVAILABLE"))?;
        match provider {
            Provider::Gmail => {
                let resolved = account::resolve_account_auth_pooled(
                    &ctx.pool,
                    &ctx.credential_key,
                    account_id,
                )
                .map_err(|_| WatchFailure::Token(UNAVAILABLE))?;
                match resolved.auth {
                    ImapAuth::OAuth2 { access_token } => Ok(access_token),
                    _ => Err(WatchFailure::UnsupportedAccount),
                }
            }
            Provider::Outlook => account::resolve_graph_token_pooled(
                &GRAPH_MAIL_ALERTS,
                &ctx.pool,
                &ctx.credential_key,
                account_id,
            )
            .map_err(|error| {
                let consent = GRAPH_MAIL_ALERTS.consent_required;
                WatchFailure::Token(if error.to_string().contains(consent) {
                    consent
                } else {
                    UNAVAILABLE
                })
            }),
        }
    }
}

/// Where tokens, providers and the Gmail topic come from.
pub struct Sources<'a> {
    pub accounts: &'a dyn MailAccounts,
    pub endpoints: Endpoints,
    pub gmail_topic: Option<&'a str>,
}

impl Sources<'static> {
    pub(super) fn store() -> Self {
        Self {
            accounts: &StoreAccounts,
            endpoints: Endpoints::default(),
            gmail_topic: GMAIL_TOPIC,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub provider: Provider,
    /// The relay mailbox the Graph subscription calls back.
    pub handle: Option<String>,
    pub subscription_id: Option<String>,
    pub expires_at: Option<u64>,
    pub watched_at: u64,
    /// The last attempt needs the user: open Ferryx and sign in again.
    pub needs_app: bool,
    /// Another installation holds the Outlook subscription, so this phone is best effort.
    #[serde(default)]
    pub held_elsewhere: bool,
    /// Alerts were turned off and the provider has not yet confirmed it stopped; every run tries
    /// again until it does or the watch expires.
    #[serde(default)]
    pub removing: bool,
    /// The relay said no other device watches this Gmail address, kept for the retry because
    /// the mailbox it asked about is gone by then.
    #[serde(default)]
    pub sole: bool,
}

fn watch_gate() -> MutexGuard<'static, ()> {
    WATCH_GATE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Alerts<'_> {
    /// By account ID.
    pub fn watches(&self) -> Result<BTreeMap<String, Watch>, AlertsError> {
        match std::fs::read(self.dir()?.join("watches.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(storage),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(storage(error)),
        }
    }

    fn save_watches(&self, watches: &BTreeMap<String, Watch>) -> Result<(), AlertsError> {
        let dir = self.dir()?;
        std::fs::create_dir_all(&dir).map_err(storage)?;
        let staging = dir.join("watches.tmp");
        std::fs::write(&staging, serde_json::to_vec(watches).map_err(storage)?)
            .and_then(|()| std::fs::rename(&staging, dir.join("watches.json")))
            .map_err(storage)
    }

    fn providers(&self, sources: &Sources) -> Providers {
        Providers::new(sources.endpoints.clone(), self.deadline)
    }

    /// The user turned alerts on for a Gmail or Outlook account. It stays listed when this
    /// attempt fails, so later runs try again.
    pub fn watch(
        &self,
        account_id: &str,
        sources: &Sources,
        google_id_token: Option<String>,
    ) -> Result<(), WatchFailure> {
        let _gate = watch_gate();
        let mut watches = self.watches()?;
        let provider = sources.accounts.provider(account_id)?;
        let watch = watches.entry(account_id.to_string()).or_insert(Watch {
            provider,
            handle: None,
            subscription_id: None,
            expires_at: None,
            watched_at: 0,
            needs_app: false,
            held_elsewhere: false,
            removing: false,
            sole: false,
        });
        watch.removing = false;
        watch.sole = false;
        // Turning alerts on always starts the Gmail watch again.
        watch.watched_at = 0;
        let outcome = self.refresh(account_id, watch, Trigger::Routine, sources, google_id_token);
        watch.needs_app = outcome.as_ref().is_err_and(|failure| !held_elsewhere(failure));
        watch.held_elsewhere = outcome.as_ref().is_err_and(held_elsewhere);
        self.save_watches(&watches)?;
        self.publish_extension();
        outcome
    }

    /// Renews what is due. `event` is a lifecycle signal for one relay mailbox.
    pub fn maintain_watches(
        &self,
        sources: &Sources,
        event: Option<(&str, Trigger)>,
    ) -> Result<(), WatchFailure> {
        let _gate = watch_gate();
        let mut watches = self.watches()?;
        let mut first_failure = Ok(());
        let mut removed = Vec::new();
        for (account_id, watch) in &mut watches {
            if watch.removing {
                match self.remove_at_provider(account_id, watch, sources) {
                    Ok(()) => removed.push(account_id.clone()),
                    // The provider dropped it on its own by now.
                    Err(_) if watch.expires_at.is_none_or(|at| at <= self.now) => {
                        removed.push(account_id.clone())
                    }
                    Err(failure) => first_failure = first_failure.and(Err(failure)),
                }
                continue;
            }
            let mailbox = self.mailbox(account_id)?.and_then(|m| m.handle);
            let trigger = event
                .filter(|(handle, _)| mailbox.as_deref() == Some(*handle))
                .map_or(Trigger::Routine, |(_, trigger)| trigger);
            match self.refresh(account_id, watch, trigger, sources, None) {
                Ok(()) => {
                    watch.needs_app = false;
                    watch.held_elsewhere = false;
                }
                Err(failure) if held_elsewhere(&failure) => {
                    watch.needs_app = false;
                    watch.held_elsewhere = true;
                    first_failure = first_failure.and(Err(failure));
                }
                Err(failure) => {
                    watch.needs_app |= trigger != Trigger::Routine
                        || matches!(
                            failure,
                            WatchFailure::Token(_)
                                | WatchFailure::NeedsGoogleSignIn
                                | WatchFailure::Provider(
                                    WatchError::LoginRevoked | WatchError::Forbidden
                                )
                        );
                    first_failure = first_failure.and(Err(failure));
                }
            }
        }
        if !watches.is_empty() {
            watches.retain(|account_id, _| !removed.contains(account_id));
            self.save_watches(&watches)?;
        }
        first_failure
    }

    /// [`Self::maintain_watches`], calling `notify` when a watch newly waits for the user.
    pub(super) fn maintain_and_notify(
        &self,
        sources: &Sources,
        event: Option<(&str, Trigger)>,
        notify: impl FnOnce(),
    ) -> Result<(), WatchFailure> {
        let waiting = || -> Result<BTreeSet<String>, AlertsError> {
            Ok(self
                .watches()?
                .into_iter()
                .filter(|(_, watch)| watch.needs_app)
                .map(|(id, _)| id)
                .collect())
        };
        let before = waiting()?;
        let outcome = self.maintain_watches(sources, event);
        if waiting()?.difference(&before).next().is_some() {
            notify();
        }
        outcome
    }

    fn refresh(
        &self,
        account_id: &str,
        watch: &mut Watch,
        trigger: Trigger,
        sources: &Sources,
        google_id_token: Option<String>,
    ) -> Result<(), WatchFailure> {
        match watch.provider {
            Provider::Gmail => {
                self.refresh_gmail(account_id, watch, trigger, sources, google_id_token)
            }
            Provider::Outlook => self.refresh_outlook(account_id, watch, trigger, sources),
        }
    }

    fn refresh_gmail(
        &self,
        account_id: &str,
        watch: &mut Watch,
        trigger: Trigger,
        sources: &Sources,
        google_id_token: Option<String>,
    ) -> Result<(), WatchFailure> {
        let topic = sources
            .gmail_topic
            .ok_or(WatchFailure::Unconfigured("FERRYX_MAIL_GMAIL_TOPIC"))?;
        let registered = self.mailbox(account_id)?.is_some_and(|m| m.handle.is_some());
        let current = watch
            .expires_at
            .filter(|_| watch.watched_at > 0)
            .map(|expires_at| (watch.watched_at, expires_at));
        if registered && trigger == Trigger::Routine && !gmail_due(current, self.now) {
            return Ok(());
        }
        // Checked before Google is asked: a watch nothing is registered for reaches nobody.
        if !registered && google_id_token.is_none() {
            return Err(WatchFailure::NeedsGoogleSignIn);
        }
        let token = sources.accounts.token(account_id, Provider::Gmail)?;
        let expires_at = self.providers(sources).gmail_watch(&token, topic)?;
        let settings = MailboxSettings {
            expires_at: Some(expires_at),
            ..MailboxSettings::default()
        };
        if registered {
            self.update_mailbox(account_id, &settings)?;
        } else {
            self.create_mailbox(
                account_id,
                &NewMailbox {
                    provider: "gmail".to_string(),
                    google_id_token,
                    settings,
                },
            )?;
        }
        watch.expires_at = Some(expires_at);
        watch.watched_at = self.now;
        Ok(())
    }

    fn refresh_outlook(
        &self,
        account_id: &str,
        watch: &mut Watch,
        trigger: Trigger,
        sources: &Sources,
    ) -> Result<(), WatchFailure> {
        let handle = match self.mailbox(account_id)?.and_then(|m| m.handle) {
            Some(handle) => handle,
            None => self
                .create_mailbox(
                    account_id,
                    &NewMailbox {
                        provider: "outlook".to_string(),
                        google_id_token: None,
                        settings: MailboxSettings::default(),
                    },
                )?
                .handle
                .ok_or(AlertsError::NoMailbox)?,
        };
        let current = watch
            .subscription_id
            .clone()
            .zip(watch.expires_at)
            .map(|(id, expires_at)| Subscription { id, expires_at });
        // A subscription of an earlier relay mailbox calls back a dead address.
        let trigger = if current.is_some() && watch.handle.as_ref() != Some(&handle) {
            Trigger::Recreate
        } else {
            trigger
        };
        let plan = outlook_plan(current.as_ref(), trigger, self.now);
        if plan == Plan::Keep {
            return Ok(());
        }
        let token = sources.accounts.token(account_id, Provider::Outlook)?;
        let providers = self.providers(sources);
        if let (Plan::Renew, Some(current)) = (plan, &current) {
            match providers.graph_renew(&token, &current.id, self.now) {
                Ok(renewed) => {
                    watch.expires_at = Some(renewed.expires_at);
                    self.update_mailbox(
                        account_id,
                        &MailboxSettings {
                            expires_at: Some(renewed.expires_at),
                            ..MailboxSettings::default()
                        },
                    )?;
                    return Ok(());
                }
                Err(WatchError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(current) = &current {
            providers.graph_delete(&token, &current.id)?;
            watch.subscription_id = None;
        }
        let client_state = client::random_id();
        // Stored first: the relay checks it as soon as Graph starts calling.
        self.update_mailbox(
            account_id,
            &MailboxSettings {
                client_state: Some(client_state.clone()),
                ..MailboxSettings::default()
            },
        )?;
        let url = format!("{}/api/mail/v1/outlook/{handle}", self.relay.url);
        let created = providers.graph_create(
            &token,
            &Callback {
                lifecycle_url: format!("{url}/lifecycle"),
                notification_url: url,
                client_state,
            },
            self.now,
        )?;
        watch.handle = Some(handle);
        watch.subscription_id = Some(created.id.clone());
        watch.expires_at = Some(created.expires_at);
        self.update_mailbox(
            account_id,
            &MailboxSettings {
                provider_subscription_id: Some(created.id),
                expires_at: Some(created.expires_at),
                ..MailboxSettings::default()
            },
        )?;
        Ok(())
    }

    /// Whether another device also watches the account's Gmail address; unknown counts as yes.
    fn gmail_shared(&self, account_id: &str) -> Result<bool, AlertsError> {
        let Some(handle) = self.mailbox(account_id)?.and_then(|m| m.handle) else {
            return Ok(true);
        };
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(true);
        };
        Ok(self
            .remote_mailboxes(&mut state)?
            .iter()
            .find(|m| m["mailboxHandle"].as_str() == Some(handle.as_str()))
            .and_then(|m| m["sharedWithOtherDevices"].as_bool())
            .unwrap_or(true))
    }

    /// Removes the account's provider watch. A removal that fails stays listed as
    /// [`Watch::removing`] and is retried by every run until the watch expires at the provider.
    pub fn unwatch(&self, account_id: &str, sources: &Sources) -> Result<(), WatchFailure> {
        let _gate = watch_gate();
        let mut watches = self.watches()?;
        let Some(watch) = watches.get_mut(account_id) else {
            return Ok(());
        };
        watch.removing = true;
        watch.needs_app = false;
        // Saved first: a process that ends during the request still retries.
        self.save_watches(&watches)?;
        self.publish_extension();
        let Some(watch) = watches.get_mut(account_id) else {
            return Ok(());
        };
        let outcome = self.remove_at_provider(account_id, watch, sources);
        if outcome.is_ok() {
            watches.remove(account_id);
        }
        self.save_watches(&watches)?;
        outcome
    }

    /// `users.stop` ends a Gmail watch for every device, so it is called only when the relay says
    /// no other device watches the address.
    fn remove_at_provider(
        &self,
        account_id: &str,
        watch: &mut Watch,
        sources: &Sources,
    ) -> Result<(), WatchFailure> {
        let providers = self.providers(sources);
        match watch.provider {
            Provider::Gmail => {
                // A watch Google never accepted has nothing to stop.
                if watch.expires_at.is_some() && (watch.sole || !self.gmail_shared(account_id)?) {
                    watch.sole = true;
                    let token = sources.accounts.token(account_id, Provider::Gmail)?;
                    providers.gmail_stop(&token)?;
                }
            }
            Provider::Outlook => {
                if let Some(id) = &watch.subscription_id {
                    let token = sources.accounts.token(account_id, Provider::Outlook)?;
                    providers.graph_delete(&token, id)?;
                }
            }
        }
        Ok(())
    }

    /// The mail store was reset: there are no tokens left to remove anything with.
    pub(super) fn forget_watches(&self) -> Result<(), AlertsError> {
        let _gate = watch_gate();
        match std::fs::remove_file(self.dir()?.join("watches.json")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(storage(error)),
            _ => {
                self.publish_extension();
                Ok(())
            }
        }
    }

    /// Publishes the alert settings for the native alert code, then keeps the notification
    /// extension's credential list equal to the watch list.
    pub(super) fn publish_extension(&self) {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        super::rules::publish();
        #[cfg(target_os = "ios")]
        super::extension::publish(self);
    }

    /// Renews what is due, once this process has the store open.
    pub(super) fn maintain_if_open(&self) {
        if host::is_open() {
            report_watch(self.maintain_watches(&Sources::store(), None));
            self.publish_extension();
            self.maintain_fast(&super::fast::FastSources::store());
        }
    }
}

fn report_watch(result: Result<(), WatchFailure>) {
    if let Err(failure) = result {
        eprintln!("a mail watch was not maintained: {failure}");
    }
}

fn lifecycle_event(signal: Option<&MailSignal>) -> Option<(&str, Trigger)> {
    match signal? {
        MailSignal::SubscriptionAction { mailbox, action } => match action {
            SubscriptionAction::Reauthorize => Some((mailbox, Trigger::Reauthorize)),
            SubscriptionAction::Recreate => Some((mailbox, Trigger::Recreate)),
            _ => None,
        },
        _ => None,
    }
}

/// Opens an existing store in a process woken for a lifecycle signal, which ran no sync.
fn open_store(platform: &dyn MailPlatform) -> Result<(), String> {
    let store = keystore::open_store_key(platform).map_err(|error| error.code().to_string())?;
    host::open_idle(&store.data_dir, *store.key).map_err(|error| error.to_string())?;
    Ok(())
}

/// The watch part of every background hook.
pub(super) fn after_hook(
    platform: &dyn MailPlatform,
    signal: Option<&MailSignal>,
    deadline: Instant,
) {
    let alerts = Alerts::new(platform, Relay::from_build()).until(deadline);
    if !alerts.watches().is_ok_and(|watches| !watches.is_empty()) {
        return;
    }
    if !host::is_open() {
        if let Err(error) = open_store(platform) {
            eprintln!("a mail watch was not maintained: {error}");
            return;
        }
    }
    report_watch(alerts.maintain_and_notify(
        &Sources::store(),
        lifecycle_event(signal),
        || {
            // The relay's own attention notice is already on screen.
            if matches!(signal, Some(MailSignal::AttentionNotice)) {
                return;
            }
            if let Err(error) = crate::mail::notices::post_attention() {
                eprintln!("the mail attention notice was not posted: {error}");
            }
        },
    ));
    alerts.publish_extension();
}

/// Called before an account is deleted, while its tokens still exist.
pub(crate) fn account_removing(mail: &MailHost, account_id: &str) {
    match mail.platform() {
        Ok(platform) => {
            let alerts = Alerts::new(platform.as_ref(), Relay::from_build())
                .until(Instant::now() + REMOVAL_BUDGET);
            report_watch(alerts.unwatch(account_id, &Sources::store()));
        }
        Err(error) => eprintln!("the mail watch was not removed: {error}"),
    }
}

async fn on_alerts<T: Send + 'static>(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: &str,
    work: impl FnOnce(&Alerts) -> Result<T, WatchFailure> + Send + 'static,
) -> Result<T, MailCommandError> {
    mail.authorize(launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        host.ensure_open()?;
        let platform = host.platform()?;
        work(&Alerts::new(platform.as_ref(), Relay::from_build()))
            .map_err(|failure| MailCommandError::new(&failure.code(), failure.to_string()))
    })
    .await
}

/// Turns new-mail alerts on for one account. Gmail needs the ID token of
/// `cmd_mail_google_id_token` the first time.
#[tauri::command]
pub async fn cmd_mail_alerts_watch(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
    google_id_token: Option<String>,
) -> Result<(), MailCommandError> {
    on_alerts(mail, &launch, move |alerts| {
        alerts.watch(&account_id, &Sources::store(), google_id_token)
    })
    .await
}

#[tauri::command]
pub async fn cmd_mail_alerts_unwatch(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
) -> Result<(), MailCommandError> {
    on_alerts(mail, &launch, move |alerts| {
        // The provider first: the relay mailbox says whether another device shares the watch.
        report_watch(alerts.unwatch(&account_id, &Sources::store()));
        alerts.delete_mailbox(&account_id)?;
        Ok(())
    })
    .await
}

/// The accounts whose watch waits for the user.
#[tauri::command]
pub async fn cmd_mail_alerts_attention(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<Vec<String>, MailCommandError> {
    on_alerts(mail, &launch, |alerts| {
        Ok(alerts
            .watches()?
            .into_iter()
            .filter(|(_, watch)| watch.needs_app)
            .map(|(id, _)| id)
            .collect())
    })
    .await
}
