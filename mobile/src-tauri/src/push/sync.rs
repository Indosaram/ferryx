//! The receive-only pass a background hook runs.

use std::sync::Arc;
use std::time::Instant;

use ferryx_mail::host::{self, AccountRunStatus, RunOnceReport};

use super::hook::HookOutcome;
use super::Syncer;
#[cfg(target_os = "android")]
use ferryx_mail::alert_policy;

use crate::mail::alerts::{Alerts, Relay};
use crate::mail::arrivals;
use crate::mail::commands::MailHost;
use crate::mail::keystore::{self, MailPlatform};

#[cfg_attr(
    not(any(target_os = "android", target_os = "ios", test)),
    allow(dead_code)
)]
pub enum PhoneSync {
    /// The process hosts the app: its host opens the store, so events reach the webview.
    App(Arc<MailHost>),
    /// A process woken without the app.
    Cold(Box<dyn MailPlatform>),
}

impl PhoneSync {
    /// Opens an existing store without starting workers. `Some` when no pass is to be run.
    fn open(&self) -> Result<Option<HookOutcome>, String> {
        // A phone that only receives agent alerts has no mail store, and must not get one here.
        let nothing = Some(HookOutcome::Synced { inserted: 0 });
        match self {
            Self::App(app) => {
                if !app.configured().map_err(|error| error.code)? {
                    return Ok(nothing);
                }
                app.ensure_open().map_err(|error| error.code)?;
                Ok(app
                    .lifecycle
                    .workers_running()
                    .then_some(HookOutcome::LeftToWorkers))
            }
            Self::Cold(platform) => {
                let data_dir = platform.data_dir().map_err(|error| format!("{error:?}"))?;
                if !host::db_path(&data_dir).exists() {
                    return Ok(nothing);
                }
                let store = keystore::open_store_key(platform.as_ref())
                    .map_err(|error| error.code().to_string())?;
                host::open_idle(&store.data_dir, *store.key).map_err(|error| error.to_string())?;
                Ok(None)
            }
        }
    }

    /// The report is absent when no pass ran.
    fn pass(&self, deadline: Instant) -> Result<(HookOutcome, Option<RunOnceReport>), String> {
        if let Some(outcome) = self.open()? {
            return Ok((outcome, None));
        }
        let ctx = ferryx_mail::state::ctx().map_err(|error| error.to_string())?;
        let accounts: Vec<String> = ferryx_mail::read::list_accounts(&ctx)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|account| account.id)
            .collect();
        let report = host::run_once(deadline, &accounts).map_err(|error| error.to_string())?;
        let mut slots = Default::default();
        self.with_platform(&mut |platform| {
            let alerts = Alerts::new(platform, Relay::from_build());
            // The pass may have added messages to muted threads or applied synced decisions.
            alerts.publish_extension();
            match alerts.slots() {
                Ok(found) => slots = found,
                Err(error) => eprintln!("the fast alert slots were not read: {error}"),
            }
        });
        arrivals::announce_report(&report, &slots);
        Ok((outcome_of(&report), Some(report)))
    }
}

impl Syncer for PhoneSync {
    fn with_platform(&self, work: &mut dyn FnMut(&dyn MailPlatform)) {
        match self {
            Self::App(app) => match app.platform() {
                Ok(platform) => work(platform.as_ref()),
                Err(error) => eprintln!("the keystore is unavailable: {error}"),
            },
            Self::Cold(platform) => work(platform.as_ref()),
        }
    }

    fn sync_all(&self, deadline: Instant) -> HookOutcome {
        self.sync_watched(None, deadline).0
    }

    fn sync_watched(&self, account_id: Option<&str>, deadline: Instant) -> (HookOutcome, bool) {
        match self.pass(deadline) {
            Ok((outcome, report)) => {
                let synced = report.is_none_or(|report| account_synced(&report, account_id));
                (outcome, synced)
            }
            Err(error) => {
                eprintln!("the background mail sync failed: {error}");
                (HookOutcome::Failed, false)
            }
        }
    }

    fn post_fallback(&self, account_id: &str) {
        #[cfg(target_os = "android")]
        {
            // An account whose alerts are off stays quiet; an unreadable setting alerts.
            let off = ferryx_mail::state::ctx()
                .and_then(|ctx| ctx.with_db(|conn| alert_policy::rule(conn, account_id)))
                .is_ok_and(|rule| rule.mode == alert_policy::AlertMode::Off);
            if off {
                return;
            }
            let id = arrivals::fallback_id(account_id);
            if let Err(error) = crate::mail::arrivals_android::show_fallback(&id) {
                eprintln!("the generic mail alert was not shown: {error}");
            }
        }
        #[cfg(not(target_os = "android"))]
        let _ = account_id;
    }
}

/// Whether the pass got through the account's Inbox (synced first), so what arrived there is
/// stored and announced. A later folder failing or running out of time does not undo that.
fn account_synced(report: &RunOnceReport, account_id: Option<&str>) -> bool {
    !report.accounts.iter().any(|account| {
        Some(account.account_id.as_str()) == account_id
            && account.status != AccountRunStatus::Complete
            && account.folders_synced == 0
    })
}

/// A pass that stored nothing and lost an account (offline, refused) is a failure.
fn outcome_of(report: &RunOnceReport) -> HookOutcome {
    let inserted = report.accounts.iter().map(|account| account.inserted).sum();
    let failed = report
        .accounts
        .iter()
        .any(|account| account.status == AccountRunStatus::Failed);
    if failed && inserted == 0 {
        HookOutcome::Failed
    } else {
        HookOutcome::Synced { inserted }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::keystore::KeystoreError;
    use ferryx_mail::host::AccountRunOutcome;
    use std::path::{Path, PathBuf};
    use zeroize::Zeroizing;

    struct Empty(tempfile::TempDir);

    impl MailPlatform for Empty {
        fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
            Ok(self.0.path().to_path_buf())
        }
        fn exclude_from_backup(&self, _: &Path) -> Result<(), KeystoreError> {
            Ok(())
        }
        fn load(&self, _: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
            panic!("no key is read without a store")
        }
        fn store(&self, _: &str, _: &[u8; 32]) -> Result<(), KeystoreError> {
            panic!("no key is created by a background hook")
        }
        fn delete(&self, _: &str) -> Result<(), KeystoreError> {
            Ok(())
        }
    }

    #[test]
    fn a_phone_without_mail_gets_no_store_from_a_hook() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = host::db_path(dir.path());
        let sync = PhoneSync::Cold(Box::new(Empty(dir)));
        assert_eq!(
            sync.sync_all(Instant::now()),
            HookOutcome::Synced { inserted: 0 }
        );
        assert!(!db.exists());
    }

    fn account(status: AccountRunStatus, inserted: usize) -> AccountRunOutcome {
        AccountRunOutcome {
            account_id: "a".into(),
            status,
            inserted,
            folders_synced: 0,
            folders_remaining: 0,
            error: None,
            arrivals: Vec::new(),
        }
    }

    #[test]
    fn only_a_pass_that_missed_the_inbox_needs_the_fallback() {
        let synced = |status, folders_synced| {
            let report = RunOnceReport {
                accounts: vec![AccountRunOutcome {
                    folders_synced,
                    ..account(status, 0)
                }],
            };
            account_synced(&report, Some("a"))
        };
        assert!(!synced(AccountRunStatus::Failed, 0));
        assert!(!synced(AccountRunStatus::Partial, 0));
        assert!(synced(AccountRunStatus::Failed, 1));
        assert!(synced(AccountRunStatus::Partial, 1));
        assert!(synced(AccountRunStatus::Complete, 0));
    }

    #[test]
    fn an_offline_pass_is_a_failure_and_stored_mail_is_not() {
        let offline = RunOnceReport {
            accounts: vec![account(AccountRunStatus::Failed, 0)],
        };
        assert_eq!(outcome_of(&offline), HookOutcome::Failed);
        let mixed = RunOnceReport {
            accounts: vec![
                account(AccountRunStatus::Failed, 0),
                account(AccountRunStatus::Partial, 2),
            ],
        };
        assert_eq!(outcome_of(&mixed), HookOutcome::Synced { inserted: 2 });
    }
}
