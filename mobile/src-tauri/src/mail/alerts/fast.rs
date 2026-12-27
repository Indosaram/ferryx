//! Fast alerts: the server watcher of a password IMAP or POP3 account. The switch is off until the
//! user agreed to the consent screen. The password leaves the phone only sealed to the watcher's
//! public key (`ferryx-mail-seal`), and the server record is removed by deleting the relay mailbox
//! through the registry's retry queue, which keeps it queued until the watcher acknowledged.
//!
//! All operations block on the keystore, the disk and the network.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ferryx_mail::account::ImapAuth;
use ferryx_mail_core::mailbox::MailProtocol;
use ferryx_mail_seal::{pinned_key, seal, Credentials, PinnedKey, PinnedKeyError, Protocol};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::settings::AlertChange;
use super::{gate, report, Alerts, AlertsError, NewMailbox, PhoneMailbox, Relay, State};
use crate::mail::arrivals::Slot;
use crate::mail::commands::{blocking, MailCommandError, MailHost};
use crate::push::hook::HookOutcome;
use crate::push::signal::{MailSignal, SignalKind};
use crate::push::{Router, Syncer};

/// The version of the consent screen's statements. A change of what it says raises it.
pub const CONSENT_VERSION: u32 = 1;

/// Refusals that another attempt cannot change.
const PERMANENT: [&str; 5] = [
    "PROVIDER_UNCONFIRMED",
    "PROVIDER_REFUSED",
    "PORT_NOT_ALLOWED",
    "ADDRESS_NOT_ALLOWED",
    "WATCH_NOT_SUPPORTED",
];

/// The consent record and switch of one account.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fast {
    pub consent_version: u32,
    /// Unix seconds.
    pub consented_at: u64,
    pub on: bool,
    /// Keyed fingerprint of the credentials the watcher accepted.
    pub uploaded: Option<String>,
    /// Of the credentials last sent, accepted or not, and the watch state number at that time.
    pub sent: Option<String>,
    pub sent_number: i64,
    /// Of credentials the mail server rejected. They are never sent again.
    pub rejected: Option<String>,
    /// The code of a permanent refusal; the switch went off with it.
    pub refused: Option<String>,
}

/// The stored accounts, as far as watching needs them.
pub trait PasswordAccounts {
    /// `None` for an account the watcher cannot sign in to (OAuth, Exchange, Graph).
    fn credentials(&self, account_id: &str) -> Result<Option<Credentials>, AlertsError>;
}

struct StoreAccounts;

impl PasswordAccounts for StoreAccounts {
    fn credentials(&self, account_id: &str) -> Result<Option<Credentials>, AlertsError> {
        let failed = |error: String| AlertsError::Storage(error);
        let ctx = ferryx_mail::state::ctx().map_err(|error| failed(error.to_string()))?;
        let conn = ctx.pool.get().map_err(|error| failed(error.to_string()))?;
        let account = ferryx_mail::account::load_account(&conn, account_id)
            .map_err(|error| failed(error.to_string()))?;
        if account.auth_type.starts_with("oauth2") || protocol_of(account.protocol).is_none() {
            return Ok(None);
        }
        let resolved =
            ferryx_mail::account::resolve_account_auth(&conn, &ctx.credential_key, account_id)
                .map_err(|error| failed(error.to_string()))?;
        let ImapAuth::Password(password) = resolved.auth else {
            return Ok(None);
        };
        Ok(
            protocol_of(resolved.account.protocol).map(|protocol| Credentials {
                protocol,
                host: resolved.account.imap_host.clone(),
                port: resolved.account.imap_port,
                username: resolved.account.username.clone(),
                password,
            }),
        )
    }
}

pub fn protocol_of(protocol: MailProtocol) -> Option<Protocol> {
    match protocol {
        MailProtocol::Imap => Some(Protocol::Imap),
        MailProtocol::Pop3 => Some(Protocol::Pop3),
        MailProtocol::Graph | MailProtocol::Ews | MailProtocol::Unknown => None,
    }
}

/// POP3 and Naver are checked every few minutes, other IMAP servers within a minute or two.
pub fn slow(protocol: MailProtocol, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    protocol == MailProtocol::Pop3 || host == "naver.com" || host.ends_with(".naver.com")
}

/// The code the settings screen shows when this build has no usable watcher key.
pub fn key_code(error: PinnedKeyError) -> &'static str {
    match error {
        PinnedKeyError::Unconfigured => "MAIL_WATCH_KEY_MISSING",
        PinnedKeyError::Invalid => "MAIL_WATCH_KEY_INVALID",
    }
}

pub struct FastSources<'a> {
    pub accounts: &'a dyn PasswordAccounts,
    pub key: Result<PinnedKey, PinnedKeyError>,
}

impl FastSources<'static> {
    pub(super) fn store() -> Self {
        Self {
            accounts: &StoreAccounts,
            key: pinned_key(),
        }
    }
}

fn refusal(code: &str) -> AlertsError {
    AlertsError::Relay {
        status: 409,
        code: code.to_string(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether the watcher has to get the credentials with fingerprint `print` (again).
fn needs_upload(record: &Fast, mailbox: Option<&PhoneMailbox>, print: &str) -> bool {
    if record.rejected.as_deref() == Some(print) {
        return false;
    }
    let lost = mailbox.is_none_or(|mailbox| {
        mailbox.handle.is_none()
            || !mailbox.fast
            || mailbox.watch_state.as_deref() == Some("missing")
    });
    lost || record.uploaded.as_deref() != Some(print)
}

/// The account's iPhone notification slot, created on first use and kept while the account exists.
pub(super) fn slot(state: &mut State, account_id: &str) -> String {
    let existing = state
        .mailboxes
        .get(account_id)
        .map(|mailbox| mailbox.collapse_id.clone());
    state
        .slots
        .entry(account_id.to_string())
        .or_insert_with(|| existing.unwrap_or_else(super::client::random_id))
        .clone()
}

impl Alerts<'_> {
    pub(super) fn fast_on(&self, account_id: &str) -> Result<bool, AlertsError> {
        Ok(self
            .load()?
            .is_some_and(|state| state.fast.get(account_id).is_some_and(|fast| fast.on)))
    }

    /// The accounts that ever had fast alerts, whose local alerts share one slot. They keep it
    /// after the switch goes off, so a listed push and a later local alert stay one notification.
    pub fn slots(&self) -> Result<std::collections::BTreeMap<String, Slot>, AlertsError> {
        let Some(state) = self.load()? else {
            return Ok(Default::default());
        };
        Ok(state
            .fast
            .keys()
            .filter_map(|account_id| {
                let id = state.slots.get(account_id)?.clone();
                let handle = state
                    .mailboxes
                    .get(account_id)
                    .and_then(|mailbox| mailbox.handle.clone());
                Some((account_id.clone(), Slot { id, handle }))
            })
            .collect())
    }

    /// The account a signal's mailbox belongs or belonged to.
    pub(crate) fn account_of(&self, handle: &str) -> Option<String> {
        let state = self.load().ok()??;
        state
            .mailboxes
            .iter()
            .find(|(_, mailbox)| mailbox.handle.as_deref() == Some(handle))
            .map(|(account_id, _)| account_id.clone())
            .or_else(|| {
                state
                    .deletions
                    .iter()
                    .find(|deletion| deletion.handle.as_deref() == Some(handle))
                    .map(|deletion| deletion.account_id.clone())
            })
    }

    /// The agree action of the consent screen. The paired computer's capability is revoked first;
    /// the switch stays off when the relay does not confirm that.
    pub fn turn_fast_on(
        &self,
        account_id: &str,
        consent_version: u32,
        sources: &FastSources,
    ) -> Result<AlertChange, AlertsError> {
        let stopped = |problem: String| {
            Ok(AlertChange {
                problem: Some(problem),
                revoked_handle: None,
            })
        };
        if consent_version != CONSENT_VERSION {
            return stopped("MAIL_WATCH_CONSENT".to_string());
        }
        if let Err(error) = &sources.key {
            return stopped(key_code(*error).to_string());
        }
        if sources.accounts.credentials(account_id)?.is_none() {
            return stopped("MAIL_WATCH_UNSUPPORTED".to_string());
        }
        let revoked_handle = match self.revoke_computer(account_id) {
            Ok(revoked) => revoked,
            Err(error) => return stopped(error.code()),
        };
        {
            let _gate = gate();
            let mut state = self.open()?;
            let rejected = state.fast.get(account_id).and_then(|f| f.rejected.clone());
            state.fast.insert(
                account_id.to_string(),
                Fast {
                    consent_version,
                    consented_at: self.now,
                    on: true,
                    rejected,
                    ..Fast::default()
                },
            );
            slot(&mut state, account_id);
            self.save(&state)?;
        }
        Ok(AlertChange {
            problem: self
                .upload(account_id, sources)
                .err()
                .map(|error| error.code()),
            revoked_handle,
        })
    }

    /// Removes the account's capability of a paired computer and waits for the relay to confirm.
    fn revoke_computer(&self, account_id: &str) -> Result<Option<String>, AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(None);
        };
        let revoked = state.hosts.remove(account_id);
        if let Some(handle) = &revoked {
            state.host_removals.push(handle.clone());
            self.save(&state)?;
        }
        let Some(handle) = state
            .mailboxes
            .get(account_id)
            .and_then(|mailbox| mailbox.handle.clone())
        else {
            return Ok(revoked);
        };
        if state.host_removals.contains(&handle) {
            self.flush_host_removals(&mut state)?;
            if state.host_removals.contains(&handle) {
                return Err(AlertsError::NotRegistered);
            }
        }
        Ok(revoked)
    }

    /// The switch went off; the caller removes the server record.
    pub(super) fn switch_fast_off(&self, account_id: &str) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        let Some(fast) = state.fast.get_mut(account_id) else {
            return Ok(());
        };
        fast.on = false;
        fast.refused = None;
        fast.uploaded = None;
        if state.mailboxes.get(account_id).is_some_and(|m| m.fast) {
            state.queue_deletion(account_id);
        }
        self.save(&state)
    }

    /// Turns fast alerts off. The deletion stays queued until the watcher acknowledged it.
    pub fn turn_fast_off(&self, account_id: &str) -> Result<(), AlertsError> {
        self.switch_fast_off(account_id)?;
        report(self.run(super::Reason::FastAlertsSwitched));
        Ok(())
    }

    /// The account is gone: its consent record and slot go with it.
    pub(super) fn forget_fast(&self, account_id: &str) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        state.fast.remove(account_id);
        state.slots.remove(account_id);
        self.save(&state)
    }

    /// Uploads for every account whose switch is on and whose watcher lacks the current
    /// credentials: a first upload that did not get through, a changed password, a lost record.
    pub fn maintain_fast(&self, sources: &FastSources) {
        let accounts: Vec<String> = match self.load() {
            Ok(state) => state
                .into_iter()
                .flat_map(|state| state.fast)
                .filter(|(_, fast)| fast.on)
                .map(|(account_id, _)| account_id)
                .collect(),
            Err(error) => return report(Err(error)),
        };
        for account_id in accounts {
            report(self.upload(&account_id, sources));
        }
    }

    fn upload(&self, account_id: &str, sources: &FastSources) -> Result<(), AlertsError> {
        let key = sources
            .key
            .as_ref()
            .map_err(|error| refusal(key_code(*error)))?;
        let Some(credentials) = sources.accounts.credentials(account_id)? else {
            return Err(refusal("MAIL_WATCH_UNSUPPORTED"));
        };
        let identity = self.identity()?;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&identity.to_bytes())
            .map_err(|error| AlertsError::Storage(error.to_string()))?;
        // The serialized form holds the password; it is wiped when dropped.
        let encoded = Zeroizing::new(
            serde_json::to_vec(&credentials)
                .map_err(|error| AlertsError::Storage(error.to_string()))?,
        );
        mac.update(&encoded);
        let print = hex(&mac.finalize().into_bytes());
        {
            let _gate = gate();
            let Some(mut state) = self.load()? else {
                return Ok(());
            };
            let mailbox = state.mailboxes.get(account_id);
            let Some(fast) = state.fast.get_mut(account_id).filter(|fast| fast.on) else {
                return Ok(());
            };
            // A rejection reported after the last send is about those credentials.
            let rejected = mailbox.is_some_and(|m| {
                m.watch_state.as_deref() == Some("login-rejected")
                    && m.watch_state_num > fast.sent_number
            });
            if rejected && fast.sent.is_some() {
                fast.rejected = fast.sent.clone();
            }
            let needed = needs_upload(fast, mailbox, &print);
            self.save(&state)?;
            if !needed {
                return Ok(());
            }
        }
        let protocol = match credentials.protocol {
            Protocol::Imap => "imap",
            Protocol::Pop3 => "pop3",
        };
        let existing = self.mailbox(account_id)?.filter(|m| m.handle.is_some());
        let entry = match existing {
            Some(entry) => entry,
            None => {
                // Deleting the last mailbox unregistered this installation.
                self.register_first()?;
                self.create_mailbox(
                    account_id,
                    &NewMailbox {
                        provider: protocol.to_string(),
                        ..NewMailbox::default()
                    },
                )?
            }
        };
        let handle = entry.handle.ok_or(AlertsError::NoMailbox)?;
        let _gate = gate();
        let mut state = self.load()?.ok_or(AlertsError::NoMailbox)?;
        if !state.fast.get(account_id).is_some_and(|fast| fast.on) {
            // Turned off while the mailbox was being created.
            state.queue_deletion(account_id);
            return self.save(&state);
        }
        if state.hosts.contains_key(account_id) {
            return Err(refusal("HOST_WATCHER_ACTIVE"));
        }
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        state.envelope_version = millis.max(state.envelope_version + 1);
        let envelope = seal(
            key,
            &hex(&Sha256::digest(identity.verifying_key().to_bytes())),
            &handle,
            state.envelope_version,
            &credentials,
        )
        .map_err(|error| AlertsError::Storage(error.to_string()))?;
        let body = serde_json::to_string(&envelope)
            .map_err(|error| AlertsError::Storage(error.to_string()))?;
        let number = state.mailboxes.get_mut(account_id).map_or(0, |mailbox| {
            // Marked before the request: a lost answer must still be deleted as a watch.
            mailbox.fast = true;
            mailbox.watch_state_num
        });
        if let Some(fast) = state.fast.get_mut(account_id) {
            fast.sent = Some(print.clone());
            fast.sent_number = number;
            fast.uploaded = None;
        }
        self.save(&state)?;
        let path = format!("/mailboxes/{handle}/watch");
        let reply = self.request(&mut state, "PUT", &path, body)?;
        if reply.status == 200 {
            if let Some(mailbox) = state.mailboxes.get_mut(account_id) {
                mailbox.watch_state = reply.body["watchState"].as_str().map(str::to_string);
                mailbox.watch_state_num = reply.body["watchStateNum"].as_i64().unwrap_or(0);
            }
            if let Some(fast) = state.fast.get_mut(account_id) {
                fast.uploaded = Some(print);
            }
            return self.save(&state);
        }
        if PERMANENT.contains(&reply.code()) {
            if let Some(fast) = state.fast.get_mut(account_id) {
                fast.on = false;
                fast.refused = Some(reply.code().to_string());
            }
            state.queue_deletion(account_id);
            self.save(&state)?;
            report(self.flush_deletions(&mut state));
        } else if reply.code() == "MAILBOX_NOT_FOUND" {
            state.mailboxes.remove(account_id);
            self.save(&state)?;
        }
        Err(reply.error())
    }
}

/// A watched-arrived signal: sync, and on Android keep an alert up when the sync fails.
pub(super) fn register_handler(router: &Router, relay: Relay) {
    router.register(
        SignalKind::WatchedArrived,
        Arc::new(
            move |signal: &MailSignal, syncer: &dyn Syncer, deadline: Instant| {
                let MailSignal::WatchedArrived { mailbox } = signal else {
                    return HookOutcome::Ignored;
                };
                let mut account = None;
                syncer.with_platform(&mut |platform| {
                    account = Alerts::new(platform, relay.clone()).account_of(mailbox);
                });
                let (outcome, synced) = syncer.sync_watched(account.as_deref(), deadline);
                if !synced {
                    syncer.post_fallback(account.as_deref().unwrap_or(mailbox));
                }
                outcome
            },
        ),
    );
}

/// The agree action (`on`, with the consent version the screen showed) or turning the switch off.
#[tauri::command]
pub async fn cmd_mail_alert_fast(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
    on: bool,
    consent_version: Option<u32>,
) -> Result<AlertChange, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        host.ensure_open()?;
        let platform = host.platform()?;
        let alerts =
            Alerts::new(platform.as_ref(), Relay::from_build()).waiting(super::CONFIRM_WAIT);
        let outcome = if on {
            alerts.turn_fast_on(
                &account_id,
                consent_version.unwrap_or_default(),
                &FastSources::store(),
            )
        } else {
            alerts
                .turn_fast_off(&account_id)
                .map(|()| AlertChange::default())
        };
        let change =
            outcome.map_err(|error| MailCommandError::new(&error.code(), error.to_string()))?;
        if on && alerts.fast_on(&account_id).unwrap_or(false) {
            // The computer's capability is gone; it is not offered to reconnect.
            let ctx = ferryx_mail::state::ctx()
                .map_err(|error| MailCommandError::new("MAIL_UNAVAILABLE", error.to_string()))?;
            ctx.with_db(|conn| ferryx_mail::alert_policy::set_computer(conn, &account_id, None))
                .map_err(|error| MailCommandError::new("MAIL_UNAVAILABLE", error.to_string()))?;
        }
        Ok(change)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox(state: &str) -> PhoneMailbox {
        PhoneMailbox {
            handle: Some("h".into()),
            collapse_id: "c".into(),
            fast: true,
            watch_state: Some(state.into()),
            watch_state_num: 1,
        }
    }

    #[test]
    fn every_watcher_state_uploads_only_for_a_change_or_a_lost_record() {
        let record = Fast {
            on: true,
            uploaded: Some("p".into()),
            ..Fast::default()
        };
        for state in [
            "active",
            "login-rejected",
            "provider-refused",
            "disabled",
            "unreachable",
        ] {
            assert!(
                !needs_upload(&record, Some(&mailbox(state)), "p"),
                "{state}"
            );
            assert!(
                needs_upload(&record, Some(&mailbox(state)), "changed"),
                "{state}"
            );
        }
        assert!(needs_upload(&record, Some(&mailbox("missing")), "p"));
        assert!(needs_upload(&record, None, "p"));
        let rejected = Fast {
            rejected: Some("p".into()),
            ..record
        };
        assert!(!needs_upload(&rejected, None, "p"));
        assert!(needs_upload(
            &rejected,
            Some(&mailbox("login-rejected")),
            "changed"
        ));
    }

    #[test]
    fn pop3_and_naver_are_the_slow_checks() {
        assert!(slow(MailProtocol::Pop3, "pop.example.com"));
        assert!(slow(MailProtocol::Imap, "imap.naver.com"));
        assert!(!slow(MailProtocol::Imap, "imap.notnaver.com"));
        assert_eq!(protocol_of(MailProtocol::Ews), None);
        assert_eq!(protocol_of(MailProtocol::Graph), None);
    }
}
