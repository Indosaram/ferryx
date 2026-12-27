//! What the alert settings screen shows and changes: each account's alert state, its setting and
//! the server side that follows the setting. Turning an account off removes its provider
//! subscription, its relay mailbox and its watching computer; turning it on creates them again.
//!
//! All operations block on the keystore, the disk and the network.

use std::sync::Arc;

use ferryx_mail::alert_policy::{self, AlertComputer, AlertMode, AlertPreview, AlertRule};
use serde::Serialize;

use super::fast;
use super::watches::{Provider, Sources, Watch, WatchFailure};
use super::{system, Alerts, AlertsError, Relay, State, CONFIRM_WAIT};
use crate::mail::commands::{blocking, MailCommandError, MailHost};

/// Whether this build's notification extension can withdraw a Gmail alert, which needs Apple's
/// filtering entitlement (`ios-patches.mjs`).
const IOS_FILTERING: Option<&str> = option_env!("FERRYX_MAIL_FILTERING");

fn filtering() -> bool {
    IOS_FILTERING == Some("1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertState {
    Off,
    /// The provider signals new mail as it arrives.
    Immediate,
    /// A paired computer watches the account.
    Computer,
    /// The server watches the mailbox (fast alerts).
    Fast,
    BestEffort,
    /// This phone cannot show an alert at all.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertReason {
    /// Notifications are not allowed for Ferryx.
    Permission,
    /// No server watches this kind of account; the phone checks now and then.
    Periodic,
    /// The relay's operator switched its signals off.
    AlertsSwitchedOff,
    NotSetUp,
    NeedsSignIn,
    Unconfigured,
    NotRegistered,
    OtherDevice,
    /// FCM delivered a mail signal below the priority it was sent with.
    Downgraded,
    /// Gmail on iPhone without the filtering entitlement.
    GmailDelayed,
    ComputerLost,
    /// A computer was chosen and has to be connected again.
    ComputerPending,
    /// The watcher has not confirmed the upload yet.
    FastPending,
    LoginRejected,
    ProviderRefused,
    ProviderUnconfirmed,
    /// The server does not watch this address or port.
    ServerRefused,
    WatchDisabled,
    WatchUnreachable,
    WatchMissing,
}

/// What the watcher of an account with fast alerts on last reported.
#[derive(Clone, Copy, Default)]
pub struct FastFacts<'a> {
    pub watch_state: Option<&'a str>,
    /// The watcher accepted the current upload.
    pub accepted: bool,
}

/// Everything the state of one account follows from.
#[derive(Default)]
pub struct Facts<'a> {
    pub off: bool,
    /// `None` when the system could not be asked.
    pub permission: Option<bool>,
    /// `Some(late)` when a computer watches the account.
    pub computer: Option<bool>,
    pub computer_chosen: bool,
    /// Present while the fast-alert switch is on.
    pub fast: Option<FastFacts<'a>>,
    /// The code of the permanent refusal that switched fast alerts off.
    pub refused: Option<&'a str>,
    pub provider: &'a str,
    pub watch: Option<&'a Watch>,
    /// The relay confirmed this phone and holds the account's mailbox.
    pub registered: bool,
    /// The last check-in said the relay sends no signal.
    pub relay_off: bool,
    pub downgraded: bool,
    pub ios: bool,
    pub filtering: bool,
    pub gmail_configured: bool,
    pub now: u64,
}

pub fn state_of(facts: &Facts) -> (AlertState, Option<AlertReason>) {
    use AlertReason as Why;
    use AlertState as State;
    let late = |why| (State::BestEffort, Some(why));
    if facts.off {
        return (State::Off, None);
    }
    if facts.permission == Some(false) {
        return (State::Unavailable, Some(Why::Permission));
    }
    // Every signal comes through the relay; a password account nothing watches is unaffected.
    if facts.relay_off
        && (facts.computer.is_some()
            || facts.fast.is_some()
            || matches!(facts.provider, "gmail" | "outlook"))
    {
        return (State::Unavailable, Some(Why::AlertsSwitchedOff));
    }
    if let Some(lost) = facts.computer {
        return match (lost, facts.downgraded) {
            (true, _) => late(Why::ComputerLost),
            (false, true) => late(Why::Downgraded),
            (false, false) => (State::Computer, None),
        };
    }
    if let Some(watch) = facts.fast {
        return match watch.watch_state {
            Some("login-rejected") => late(Why::LoginRejected),
            Some("provider-refused") => late(Why::ProviderRefused),
            Some("disabled") => late(Why::WatchDisabled),
            Some("unreachable") => late(Why::WatchUnreachable),
            Some("missing") => late(Why::WatchMissing),
            Some("active") if watch.accepted && facts.registered => {
                if facts.downgraded {
                    late(Why::Downgraded)
                } else {
                    (State::Fast, None)
                }
            }
            _ => late(Why::FastPending),
        };
    }
    let gmail = facts.provider == "gmail";
    if !gmail && facts.provider != "outlook" {
        if let Some(code) = facts.refused {
            return late(match code {
                "PROVIDER_REFUSED" => Why::ProviderRefused,
                "PROVIDER_UNCONFIRMED" => Why::ProviderUnconfirmed,
                _ => Why::ServerRefused,
            });
        }
        return late(if facts.computer_chosen {
            Why::ComputerPending
        } else {
            Why::Periodic
        });
    }
    let Some(watch) = facts.watch else {
        return late(Why::NotSetUp);
    };
    if watch.held_elsewhere {
        late(Why::OtherDevice)
    } else if gmail && !facts.gmail_configured {
        late(Why::Unconfigured)
    } else if watch.needs_app {
        late(Why::NeedsSignIn)
    } else if !facts.registered {
        late(Why::NotRegistered)
    } else if watch
        .expires_at
        .is_none_or(|expires_at| expires_at <= facts.now)
    {
        late(Why::NotSetUp)
    } else if facts.downgraded {
        late(Why::Downgraded)
    } else if facts.ios && gmail && !facts.filtering {
        late(Why::GmailDelayed)
    } else {
        (State::Immediate, None)
    }
}

/// What turning an account's alerts on or off left to do.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertChange {
    /// The stable code of what stopped the alerts from being set up.
    pub problem: Option<String>,
    /// The mailbox a computer watched; it is told to stop.
    pub revoked_handle: Option<String>,
}

impl Alerts<'_> {
    /// Removes the account's provider subscription, relay mailbox and computer. What cannot be
    /// sent now stays queued.
    pub fn alerts_off(
        &self,
        account_id: &str,
        sources: &Sources,
    ) -> Result<AlertChange, AlertsError> {
        let revoked_handle = self
            .load()?
            .and_then(|state| state.hosts.get(account_id).cloned());
        self.switch_fast_off(account_id)?;
        // The provider first: the relay mailbox says whether another device shares the watch.
        if let Err(failure) = self.unwatch(account_id, sources) {
            eprintln!("a mail watch was not removed: {failure}");
        }
        if let Err(error) = self.remove_host(account_id) {
            eprintln!("the watching computer is revoked later: {error}");
        }
        if let Err(error) = self.delete_mailbox(account_id) {
            eprintln!("the mail mailbox is deleted later: {error}");
        }
        Ok(AlertChange {
            problem: None,
            revoked_handle,
        })
    }

    /// Creates the provider watch of a Gmail or Outlook account that lacks a working one.
    pub fn alerts_on(
        &self,
        account_id: &str,
        sources: &Sources,
        google_id_token: Option<String>,
    ) -> Result<AlertChange, AlertsError> {
        match sources.accounts.provider(account_id) {
            Ok(Provider::Gmail | Provider::Outlook) => {}
            Err(WatchFailure::UnsupportedAccount) => return Ok(AlertChange::default()),
            Err(failure) => {
                return Ok(AlertChange {
                    problem: Some(failure.code()),
                    revoked_handle: None,
                })
            }
        }
        let mailbox = self
            .mailbox(account_id)?
            .is_some_and(|m| m.handle.is_some());
        if !mailbox {
            // A failure shows again as the problem of the watch below, which stays listed.
            if let Err(error) = self.register_first() {
                eprintln!("mail alerts are not registered yet: {error}");
            }
        }
        let working = mailbox
            && self.watches()?.get(account_id).is_some_and(|watch| {
                !watch.removing && !watch.needs_app && watch.expires_at.is_some()
            });
        let problem = if working {
            None
        } else {
            self.watch(account_id, sources, google_id_token)
                .err()
                .map(|failure| failure.code())
        };
        Ok(AlertChange {
            problem,
            revoked_handle: None,
        })
    }
}

impl Alerts<'_> {
    /// Creates the provider watch of an account another device turned on. `false` when nothing
    /// is listed yet that later runs would retry.
    pub fn follow_turned_on(
        &self,
        account_id: &str,
        sources: &Sources,
    ) -> Result<bool, AlertsError> {
        let change = self.alerts_on(account_id, sources, None)?;
        Ok(change.problem.is_none() || self.watches()?.contains_key(account_id))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChosenComputer {
    pub key: String,
    pub label: String,
    /// Present while the relay holds the computer's capability.
    pub handle: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountAlert {
    pub account_id: String,
    pub email: String,
    pub provider: String,
    pub mode: AlertMode,
    pub preview: AlertPreview,
    pub state: AlertState,
    pub reason: Option<AlertReason>,
    /// Unix seconds.
    pub last_checked: Option<u64>,
    pub computer: Option<ChosenComputer>,
    /// The server has not yet confirmed that it removed what it held for the account.
    pub removal_pending: bool,
    /// Present for a password IMAP or POP3 account.
    pub fast: Option<FastRow>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastRow {
    pub on: bool,
    /// Why this build cannot offer fast alerts.
    pub unavailable: Option<&'static str>,
    /// Checked about every 5 minutes (POP3, Naver) rather than within 1 to 2.
    pub slow: bool,
    /// The incoming server, which picks the app password guide.
    pub server: String,
    /// The consent version the screen's statements carry.
    pub consent_version: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlertOverview {
    pub permission: Option<bool>,
    pub platform: &'static str,
    /// The iPhone notification extension may show nothing (Apple's filtering entitlement).
    pub filtering: bool,
    pub accounts: Vec<AccountAlert>,
    /// The server has not yet removed the record of an account that is no longer here.
    #[serde(rename = "removedPending")]
    pub removed_pending: bool,
}

fn fast_row(account_id: &str, state: &State) -> Result<Option<FastRow>, MailCommandError> {
    let ctx = ferryx_mail::state::ctx().map_err(unavailable)?;
    let account = {
        let conn = ctx.pool.get().map_err(unavailable)?;
        ferryx_mail::account::load_account(&conn, account_id).map_err(unavailable)?
    };
    if account.auth_type.starts_with("oauth2") || fast::protocol_of(account.protocol).is_none() {
        return Ok(None);
    }
    Ok(Some(FastRow {
        on: state.fast.get(account_id).is_some_and(|record| record.on),
        unavailable: ferryx_mail_seal::pinned_key().err().map(fast::key_code),
        slow: fast::slow(account.protocol, &account.imap_host),
        server: account.imap_host,
        consent_version: fast::CONSENT_VERSION,
    }))
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "other"
    }
}

fn unavailable(error: impl std::fmt::Display) -> MailCommandError {
    MailCommandError::new("MAIL_UNAVAILABLE", error.to_string())
}

fn failed(error: AlertsError) -> MailCommandError {
    MailCommandError::new(&error.code(), error.to_string())
}

/// Makes this phone's server side follow settings another device changed: an account turned off
/// loses it, an account turned on gets its provider watch.
pub(crate) fn follow_synced_rules(alerts: &Alerts) -> Result<(), MailCommandError> {
    let ctx = ferryx_mail::state::ctx().map_err(unavailable)?;
    let accounts = ferryx_mail::read::list_accounts(&ctx).map_err(unavailable)?;
    let watches = alerts.watches().map_err(failed)?;
    let state = alerts.load().map_err(failed)?.unwrap_or_default();
    for account in accounts {
        let (rule, turned_on) = ctx
            .with_db(|conn| {
                Ok((
                    alert_policy::rule(conn, &account.id)?,
                    alert_policy::turned_on_elsewhere(conn, &account.id)?,
                ))
            })
            .map_err(unavailable)?;
        let held = watches
            .get(&account.id)
            .is_some_and(|watch| !watch.removing)
            || state.hosts.contains_key(&account.id)
            || state
                .mailboxes
                .get(&account.id)
                .is_some_and(|mailbox| mailbox.handle.is_some());
        if rule.mode == AlertMode::Off && held {
            alerts
                .alerts_off(&account.id, &Sources::store())
                .map_err(failed)?;
        }
        if rule.mode != AlertMode::Off
            && turned_on
            && alerts
                .follow_turned_on(&account.id, &Sources::store())
                .map_err(failed)?
        {
            ctx.with_db(|conn| alert_policy::clear_turned_on(conn, &account.id))
                .map_err(unavailable)?;
        }
    }
    // A setting from another device also changes what the native alert code shows.
    alerts.publish_extension();
    Ok(())
}

fn overview(alerts: &Alerts) -> Result<AlertOverview, MailCommandError> {
    follow_synced_rules(alerts)?;
    let ctx = ferryx_mail::state::ctx().map_err(unavailable)?;
    let ids: Vec<String> = ferryx_mail::read::list_accounts(&ctx)
        .map_err(unavailable)?
        .into_iter()
        .map(|account| account.id)
        .collect();
    let permission = system::notifications_allowed()
        .map_err(|error| eprintln!("the notification permission is unknown: {error}"))
        .ok();
    let downgraded = crate::mail::delivery::downgraded()
        .map_err(|error| MailCommandError::new("MAIL_ALERTS_DELIVERY", error))?;
    let watches = alerts.watches().map_err(failed)?;
    let hosts = alerts.hosts().map_err(failed)?;
    let state = alerts.load().map_err(failed)?.unwrap_or_default();
    let removed_pending = state.deletions.iter().any(|d| !ids.contains(&d.account_id));
    let mut accounts = Vec::with_capacity(ids.len());
    for account_id in ids {
        let (email, provider) = super::hosts::account(&account_id)?;
        let conn = ctx.pool.get().map_err(unavailable)?;
        let rule = alert_policy::rule(&conn, &account_id).map_err(unavailable)?;
        let chosen = alert_policy::computer(&conn, &account_id).map_err(unavailable)?;
        let last_checked = alert_policy::last_checked(&conn, &account_id).map_err(unavailable)?;
        // The store is one connection behind a mutex.
        drop(conn);
        let host = hosts.iter().find(|host| host.account_id == account_id);
        let removing = watches.get(&account_id).is_some_and(|watch| watch.removing);
        let row = fast_row(&account_id, &state)?;
        let record = state.fast.get(&account_id);
        let watched = state.mailboxes.get(&account_id);
        let (alert_state, reason) = state_of(&Facts {
            off: rule.mode == AlertMode::Off,
            permission,
            computer: host.map(|host| host.late),
            computer_chosen: chosen.is_some(),
            fast: record.filter(|record| record.on).map(|record| FastFacts {
                // A rejected password is not sent again, so its new mailbox reports nothing.
                watch_state: if record.uploaded.is_none() && record.rejected.is_some() {
                    Some("login-rejected")
                } else {
                    watched.and_then(|m| m.watch_state.as_deref())
                },
                accepted: record.uploaded.is_some(),
            }),
            refused: record.and_then(|record| record.refused.as_deref()),
            provider: &provider,
            watch: watches.get(&account_id).filter(|watch| !watch.removing),
            registered: state.confirmed
                && state
                    .mailboxes
                    .get(&account_id)
                    .is_some_and(|m| m.handle.is_some()),
            relay_off: state.alerts_off,
            downgraded,
            ios: cfg!(target_os = "ios"),
            filtering: filtering(),
            gmail_configured: Sources::store().gmail_topic.is_some(),
            now: alerts.now,
        });
        accounts.push(AccountAlert {
            computer: chosen.map(|chosen| ChosenComputer {
                key: chosen.key,
                label: chosen.label,
                handle: state.hosts.get(&account_id).cloned(),
            }),
            removal_pending: removing || alerts.deletion_pending(&account_id).map_err(failed)?,
            account_id,
            email,
            provider,
            mode: rule.mode,
            preview: rule.preview,
            state: alert_state,
            reason,
            last_checked,
            fast: row,
        });
    }
    Ok(AlertOverview {
        permission,
        platform: platform_name(),
        filtering: filtering(),
        accounts,
        removed_pending,
    })
}

async fn on_alerts<T: Send + 'static>(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: &str,
    work: impl FnOnce(&Alerts) -> Result<T, MailCommandError> + Send + 'static,
) -> Result<T, MailCommandError> {
    mail.authorize(launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        host.ensure_open()?;
        let platform = host.platform()?;
        work(&Alerts::new(platform.as_ref(), Relay::from_build()).waiting(CONFIRM_WAIT))
    })
    .await
}

#[tauri::command]
pub async fn cmd_mail_alert_overview(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<AlertOverview, MailCommandError> {
    let host = Arc::clone(mail.inner());
    let shown = on_alerts(mail, &launch, overview).await?;
    // A queued deletion is sent again while the screen waits for it.
    if shown.removed_pending || shown.accounts.iter().any(|account| account.removal_pending) {
        if let Ok(platform) = host.platform() {
            super::spawn_run(platform, super::Reason::Background);
        }
    }
    Ok(shown)
}

/// Saves the account's setting, then makes the server side follow it. `new_mail` is the
/// localized "New mail". Gmail needs the ID token of `cmd_mail_google_id_token` when the account
/// has no mailbox yet.
#[tauri::command]
pub async fn cmd_mail_alert_set(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
    mode: AlertMode,
    preview: AlertPreview,
    new_mail: String,
    google_id_token: Option<String>,
) -> Result<AlertChange, MailCommandError> {
    on_alerts(mail, &launch, move |alerts| {
        let ctx = ferryx_mail::state::ctx().map_err(unavailable)?;
        ctx.with_db(|conn| {
            alert_policy::set_new_mail_text(conn, &new_mail)?;
            alert_policy::set_rule(conn, &account_id, AlertRule { mode, preview })
        })
        .map_err(unavailable)?;
        let sources = Sources::store();
        let change = if mode == AlertMode::Off {
            alerts.alerts_off(&account_id, &sources)
        } else {
            alerts.alerts_on(&account_id, &sources, google_id_token)
        }
        .map_err(failed)?;
        // The preview decides what the notification extension may name.
        alerts.publish_extension();
        Ok(change)
    })
    .await
}

/// Remembers (or forgets) the computer chosen for the account, after it accepted the watch.
#[tauri::command]
pub async fn cmd_mail_alert_computer(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
    computer: Option<AlertComputer>,
) -> Result<(), MailCommandError> {
    on_alerts(mail, &launch, move |_| {
        let ctx = ferryx_mail::state::ctx().map_err(unavailable)?;
        ctx.with_db(|conn| alert_policy::set_computer(conn, &account_id, computer.as_ref()))
            .map_err(unavailable)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> Watch {
        Watch {
            provider: Provider::Gmail,
            handle: None,
            subscription_id: None,
            expires_at: Some(1_000),
            watched_at: 1,
            needs_app: false,
            held_elsewhere: false,
            removing: false,
            sole: false,
        }
    }

    fn working(watch: &Watch) -> Facts<'_> {
        Facts {
            permission: Some(true),
            provider: "gmail",
            watch: Some(watch),
            registered: true,
            gmail_configured: true,
            now: 10,
            ..Facts::default()
        }
    }

    #[test]
    fn every_state_follows_from_its_facts() {
        use AlertReason as Why;
        use AlertState as State;
        let good = watch();
        let late = |why| (State::BestEffort, Some(why));
        assert_eq!(state_of(&working(&good)), (State::Immediate, None));
        assert_eq!(
            state_of(&Facts {
                off: true,
                ..working(&good)
            }),
            (State::Off, None)
        );
        assert_eq!(
            state_of(&Facts {
                permission: Some(false),
                ..working(&good)
            }),
            (State::Unavailable, Some(Why::Permission))
        );
        let off = (State::Unavailable, Some(Why::AlertsSwitchedOff));
        assert_eq!(
            state_of(&Facts {
                relay_off: true,
                ..working(&good)
            }),
            off
        );
        assert_eq!(
            state_of(&Facts {
                relay_off: true,
                provider: "imap",
                computer: Some(false),
                ..working(&good)
            }),
            off
        );
        assert_eq!(
            state_of(&Facts {
                relay_off: true,
                provider: "imap",
                ..working(&good)
            }),
            late(Why::Periodic)
        );
        assert_eq!(
            state_of(&Facts {
                computer: Some(false),
                ..working(&good)
            }),
            (State::Computer, None)
        );
        assert_eq!(
            state_of(&Facts {
                computer: Some(true),
                ..working(&good)
            }),
            late(Why::ComputerLost)
        );
        assert_eq!(
            state_of(&Facts {
                provider: "imap",
                ..working(&good)
            }),
            late(Why::Periodic)
        );
        assert_eq!(
            state_of(&Facts {
                provider: "pop3",
                computer_chosen: true,
                ..working(&good)
            }),
            late(Why::ComputerPending)
        );
        assert_eq!(
            state_of(&Facts {
                watch: None,
                ..working(&good)
            }),
            late(Why::NotSetUp)
        );
        assert_eq!(
            state_of(&Facts {
                registered: false,
                ..working(&good)
            }),
            late(Why::NotRegistered)
        );
        assert_eq!(
            state_of(&Facts {
                downgraded: true,
                ..working(&good)
            }),
            late(Why::Downgraded)
        );
        assert_eq!(
            state_of(&Facts {
                ios: true,
                ..working(&good)
            }),
            late(Why::GmailDelayed)
        );
        assert_eq!(
            state_of(&Facts {
                ios: true,
                filtering: true,
                ..working(&good)
            }),
            (State::Immediate, None)
        );
        assert_eq!(
            state_of(&Facts {
                gmail_configured: false,
                ..working(&good)
            }),
            late(Why::Unconfigured)
        );
        assert_eq!(
            state_of(&Facts {
                now: 2_000,
                ..working(&good)
            }),
            late(Why::NotSetUp)
        );
        // Fast alerts: every watcher state replaces the fast label with its reason.
        let fast = |watch_state, accepted| Facts {
            provider: "imap",
            fast: Some(FastFacts {
                watch_state,
                accepted,
            }),
            ..working(&good)
        };
        assert_eq!(state_of(&fast(Some("active"), true)), (State::Fast, None));
        for (watch_state, why) in [
            (Some("login-rejected"), Why::LoginRejected),
            (Some("provider-refused"), Why::ProviderRefused),
            (Some("disabled"), Why::WatchDisabled),
            (Some("unreachable"), Why::WatchUnreachable),
            (Some("missing"), Why::WatchMissing),
            (None, Why::FastPending),
        ] {
            assert_eq!(state_of(&fast(watch_state, true)), late(why));
        }
        assert_eq!(
            state_of(&fast(Some("active"), false)),
            late(Why::FastPending)
        );
        assert_eq!(
            state_of(&Facts {
                downgraded: true,
                ..fast(Some("active"), true)
            }),
            late(Why::Downgraded)
        );
        for (code, why) in [
            ("PROVIDER_REFUSED", Why::ProviderRefused),
            ("PROVIDER_UNCONFIRMED", Why::ProviderUnconfirmed),
            ("PORT_NOT_ALLOWED", Why::ServerRefused),
        ] {
            let facts = Facts {
                provider: "imap",
                refused: Some(code),
                ..working(&good)
            };
            assert_eq!(state_of(&facts), late(why));
        }
        let taken = Watch {
            held_elsewhere: true,
            ..watch()
        };
        assert_eq!(state_of(&working(&taken)), late(Why::OtherDevice));
        let waiting = Watch {
            needs_app: true,
            ..watch()
        };
        assert_eq!(state_of(&working(&waiting)), late(Why::NeedsSignIn));
    }
}
