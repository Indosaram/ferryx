//! The mail commands of the phone app. `call` delegates to `ferryx_mail::dispatch`; no method is
//! reimplemented here. Every command takes the per-launch token as `launch`.

use std::sync::{Arc, Mutex};

use ferryx_mail::host::{self, MailEvent};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::ipc::Channel;
use tauri::{Manager, State};

use super::attachments::{self, Handoff};
use super::events::EventHub;
use super::gate::LaunchToken;
use super::keystore::{self, MailKeyError, MailPlatform};
use super::lifecycle::{HostEngine, Lifecycle, BACKGROUND_GRACE, SEND_GRACE};

/// Loopback sign-in methods; the phone signs in through `super::oauth`.
const UNSUPPORTED_METHODS: &[&str] = &[
    "OAuthCancel",
    "OAuthComplete",
    "OAuthLoopbackSignIn",
    "OAuthStartUrl",
];

/// The `{ code, message, details }` shape the UI reads from a rejected command.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MailCommandError {
    pub code: String,
    pub message: String,
    pub details: Value,
}

impl MailCommandError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: json!({}),
        }
    }
}

impl From<MailKeyError> for MailCommandError {
    fn from(error: MailKeyError) -> Self {
        Self {
            code: error.code().to_string(),
            message: error.to_string(),
            details: json!({ "needsReset": error.needs_reset() }),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct MailStatus {
    pub configured: bool,
    pub opened: bool,
}

type PlatformFactory = Box<dyn Fn() -> Result<Box<dyn MailPlatform>, MailKeyError> + Send + Sync>;

pub struct MailHost {
    token: LaunchToken,
    platform: PlatformFactory,
    pub events: Arc<EventHub>,
    pub lifecycle: Lifecycle,
    /// Held while opening; true once this host listens to the store and drives its workers.
    attached: Mutex<bool>,
    /// Calls under way, which may be sending.
    calls: tokio::sync::watch::Sender<usize>,
}

struct CallInFlight<'a>(&'a tokio::sync::watch::Sender<usize>);

impl Drop for CallInFlight<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, MailCommandError> + Send + 'static,
) -> Result<T, MailCommandError> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|error| MailCommandError::new("MAIL_FAILED", format!("mail task: {error}")))?
}

impl MailHost {
    pub fn new(token: LaunchToken, platform: PlatformFactory) -> Self {
        Self {
            token,
            platform,
            events: Arc::new(EventHub::default()),
            lifecycle: Lifecycle::new(Box::new(HostEngine)),
            attached: Mutex::new(false),
            calls: tokio::sync::watch::channel(0).0,
        }
    }

    /// The host of the running app, with this launch's token.
    pub fn for_app() -> Result<Self, rand::Error> {
        Ok(Self::new(
            LaunchToken::generate()?,
            Box::new(keystore::app_platform),
        ))
    }

    pub fn token(&self) -> &LaunchToken {
        &self.token
    }

    pub(crate) fn platform(&self) -> Result<Box<dyn MailPlatform>, MailKeyError> {
        (self.platform)()
    }

    /// The app-private directory that holds the mail store. Blocking.
    pub(super) fn data_dir(&self) -> Result<std::path::PathBuf, MailCommandError> {
        Ok((self.platform)()?.data_dir().map_err(MailKeyError::from)?)
    }

    pub(crate) fn authorize(&self, launch: &str) -> Result<(), MailCommandError> {
        if self.token.matches(launch) {
            Ok(())
        } else {
            Err(MailCommandError::new(
                "MAIL_DENIED",
                "mail commands are only available to the Ferryx app",
            ))
        }
    }

    /// Opens the store on first use and starts its workers in the foreground. Blocking.
    /// A background hook may have opened the store before this host existed.
    pub(crate) fn ensure_open(&self) -> Result<(), MailCommandError> {
        let mut attached = self
            .attached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *attached {
            return Ok(());
        }
        let platform = (self.platform)()?;
        let store = keystore::open_store_key(platform.as_ref())?;
        let events = host::open_idle(&store.data_dir, *store.key)
            .map_err(|error| MailCommandError::new("MAIL_UNAVAILABLE", error.to_string()))?;
        tauri::async_runtime::spawn(Arc::clone(&self.events).pump(events.subscribe()));
        self.events.publish(&MailEvent::Lifecycle {
            state: "ready".into(),
            generation: 1,
        });
        if let Err(error) = self.lifecycle.start_if_foreground() {
            eprintln!("mail workers did not start: {error}");
        }
        *attached = true;
        Ok(())
    }

    /// Whether a store exists, without creating one or reading its key. Blocking.
    pub(crate) fn configured(&self) -> Result<bool, MailCommandError> {
        Ok(host::db_path(&self.data_dir()?).exists())
    }

    /// Opens an existing store at launch, so its workers run and cached mail is ready. Blocking.
    pub fn open_configured(&self) {
        let outcome = self.configured().and_then(|configured| {
            if configured {
                self.ensure_open()
            } else {
                Ok(())
            }
        });
        // The first mail call reports the same failure to the screen that can act on it.
        if let Err(error) = outcome {
            eprintln!("mail did not open at launch: {}", error.code);
        }
    }

    /// The accounts of the store; none without a store. Blocking.
    pub(crate) fn account_ids(&self) -> Result<Vec<String>, MailCommandError> {
        if !self.configured()? {
            return Ok(Vec::new());
        }
        self.ensure_open()?;
        let unavailable = |error: String| MailCommandError::new("MAIL_UNAVAILABLE", error);
        let ctx = ferryx_mail::state::ctx().map_err(|error| unavailable(error.to_string()))?;
        let accounts = ferryx_mail::read::list_accounts(&ctx)
            .map_err(|error| unavailable(error.to_string()))?;
        Ok(accounts.into_iter().map(|account| account.id).collect())
    }

    pub async fn call(
        self: Arc<Self>,
        launch: &str,
        method: String,
        args: Value,
    ) -> Result<Value, MailCommandError> {
        self.authorize(launch)?;
        if UNSUPPORTED_METHODS.contains(&method.as_str()) {
            let mut error = MailCommandError::new(
                "MAIL_UNSUPPORTED",
                format!("{method} is not available on this phone yet"),
            );
            error.details = json!({ "method": method, "feature": "oauth" });
            return Err(error);
        }
        // Parts of the engine read the store before their first await, so the whole call runs
        // on a blocking thread.
        blocking(move || {
            self.ensure_open()?;
            self.calls.send_modify(|count| *count += 1);
            let _in_flight = CallInFlight(&self.calls);
            let removed = (method == "DeleteAccount")
                .then(|| args.get(0).and_then(Value::as_str).map(str::to_string))
                .flatten();
            if let Some(account_id) = &removed {
                // While the account's tokens still exist.
                super::alerts::watches::account_removing(&self, account_id);
            }
            let result =
                tauri::async_runtime::block_on(ferryx_mail::dispatch::dispatch(&method, args))
                    .map_err(|error| MailCommandError::new(error.code(), error.to_string()))?;
            if let Some(account_id) = removed {
                super::alerts::account_removed(&self, &account_id);
                super::delivery::reconcile_periodic(&self);
            }
            if method == "UpdateAccount" {
                super::alerts::account_changed(&self);
            }
            if matches!(
                method.as_str(),
                "MuteThread"
                    | "UnmuteThread"
                    | "CreateMailRule"
                    | "UpdateMailRule"
                    | "DeleteMailRule"
                    | "ReorderMailRules"
            ) {
                super::alerts::decisions_changed(&self);
            }
            Ok(result)
        })
        .await
    }

    /// Resolves once no call and no worker delivery is under way.
    async fn settled(&self) {
        // The sender lives in `self`, so the channel cannot close.
        let _ = self.calls.subscribe().wait_for(|count| *count == 0).await;
        host::sends_settled().await;
    }

    /// The validated cache file behind `path`. Blocking.
    fn attachment(&self, path: &str) -> Result<std::path::PathBuf, MailCommandError> {
        attachments::cached(&self.data_dir()?, path)
    }
}

/// The app left the foreground: keep the workers for the grace period, then stop them.
pub fn on_background<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let host = Arc::clone(app.state::<Arc<MailHost>>().inner());
    let generation = host.lifecycle.background();
    super::oauth::suspended();
    // A closed app relies on the periodic job, so it is scheduled or cancelled on the way out.
    let periodic = Arc::clone(&host);
    tauri::async_runtime::spawn_blocking(move || super::delivery::reconcile_periodic(&periodic));
    #[cfg(target_os = "ios")]
    let task = super::lifecycle_ios::BackgroundTask::begin(app);
    #[cfg(target_os = "ios")]
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(BACKGROUND_GRACE).await;
        // iOS also reports a pulled-down notification shade as suspended, and may not
        // report the return from it: stop only an app that really is in the background.
        #[cfg(target_os = "ios")]
        while host.lifecycle.is_current(generation)
            && !super::lifecycle_ios::in_background(&app).await
        {
            tokio::time::sleep(BACKGROUND_GRACE).await;
        }
        if host.lifecycle.is_current(generation) {
            let expiring = Arc::clone(&host);
            let stopped =
                tauri::async_runtime::spawn_blocking(move || expiring.lifecycle.expire(generation))
                    .await
                    .unwrap_or(false);
            if stopped {
                if tokio::time::timeout(SEND_GRACE, host.settled())
                    .await
                    .is_err()
                {
                    eprintln!("a mail delivery is still under way at suspension");
                }
                super::notices::backgrounded().await;
            }
        }
        #[cfg(target_os = "ios")]
        task.end();
    });
}

/// The app came back: restart workers that the grace period stopped.
pub fn on_foreground<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    super::oauth::resume(app);
    super::notices::foregrounded();
    let host = Arc::clone(app.state::<Arc<MailHost>>().inner());
    if let Ok(platform) = host.platform() {
        super::alerts::spawn_run(platform, super::alerts::foreground_reason());
    }
    let restart = host.lifecycle.foreground();
    tauri::async_runtime::spawn_blocking(move || {
        if restart {
            if let Err(error) = host.lifecycle.start_if_foreground() {
                eprintln!("mail workers did not restart: {error}");
            }
        }
        // A sync may have turned an account's alerts off since the app was last in front.
        if ferryx_mail::host::is_open() {
            if let Ok(platform) = host.platform() {
                let alerts = super::alerts::Alerts::new(
                    platform.as_ref(),
                    super::alerts::Relay::from_build(),
                );
                if let Err(error) = super::alerts::settings::follow_synced_rules(&alerts) {
                    eprintln!("synced alert settings were not applied: {}", error.code);
                }
            }
        }
    });
}

#[tauri::command]
pub async fn cmd_mail_call(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    method: String,
    args: Value,
) -> Result<Value, MailCommandError> {
    Arc::clone(mail.inner()).call(&launch, method, args).await
}

#[tauri::command]
pub async fn cmd_mail_status(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<MailStatus, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        Ok(MailStatus {
            configured: host.configured()?,
            opened: host::is_open(),
        })
    })
    .await
}

/// Subscribes without creating or opening the store.
#[tauri::command]
pub fn cmd_mail_subscribe(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    on_event: Channel<MailEvent>,
) -> Result<u64, MailCommandError> {
    mail.authorize(&launch)?;
    Ok(mail
        .events
        .subscribe(Box::new(move |event| on_event.send(event.clone()).is_ok())))
}

#[tauri::command]
pub fn cmd_mail_unsubscribe(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    subscription: u64,
) -> Result<(), MailCommandError> {
    mail.authorize(&launch)?;
    mail.events.unsubscribe(subscription);
    Ok(())
}

async fn hand_off(
    window: tauri::WebviewWindow,
    mail: Arc<MailHost>,
    launch: String,
    path: String,
    action: Handoff,
) -> Result<bool, MailCommandError> {
    mail.authorize(&launch)?;
    let file = blocking(move || mail.attachment(&path)).await?;
    attachments::hand_off(&window, file, action).await
}

#[tauri::command]
pub async fn cmd_mail_open_attachment(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    path: String,
) -> Result<bool, MailCommandError> {
    hand_off(
        window,
        Arc::clone(mail.inner()),
        launch,
        path,
        Handoff::Open,
    )
    .await
}

/// `false`: the user dismissed the sheet and nothing was saved.
#[tauri::command]
pub async fn cmd_mail_save_attachment(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    path: String,
) -> Result<bool, MailCommandError> {
    hand_off(
        window,
        Arc::clone(mail.inner()),
        launch,
        path,
        Handoff::Save,
    )
    .await
}

#[tauri::command]
pub async fn cmd_mail_share_attachment(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    path: String,
) -> Result<bool, MailCommandError> {
    hand_off(
        window,
        Arc::clone(mail.inner()),
        launch,
        path,
        Handoff::Share,
    )
    .await
}

/// The bytes of a fetched attachment, for inline previews.
#[tauri::command]
pub async fn cmd_mail_read_attachment(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    path: String,
) -> Result<tauri::ipc::Response, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        let file = host.attachment(&path)?;
        std::fs::read(file)
            .map(tauri::ipc::Response::new)
            .map_err(|error| MailCommandError::new("MAIL_STORAGE", error.to_string()))
    })
    .await
}

/// Deletes an unreadable store and its key once the user confirmed it.
#[tauri::command]
pub async fn cmd_mail_reset(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    confirmed: bool,
) -> Result<(), MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        let platform = (host.platform)()?;
        keystore::reset_store(platform.as_ref(), confirmed)?;
        super::alerts::all_accounts_removed(&host);
        super::delivery::reconcile_periodic(&host);
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::keystore::KeystoreError;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use zeroize::Zeroizing;

    #[derive(Clone)]
    struct TestPlatform {
        dir: Arc<tempfile::TempDir>,
        secrets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl MailPlatform for TestPlatform {
        fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
            Ok(self.dir.path().to_path_buf())
        }

        fn exclude_from_backup(&self, _: &Path) -> Result<(), KeystoreError> {
            Ok(())
        }

        fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
            Ok(self
                .secrets
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .map(Zeroizing::new))
        }

        fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
            self.secrets
                .lock()
                .unwrap()
                .insert(name.to_string(), secret.to_vec());
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<(), KeystoreError> {
            self.secrets.lock().unwrap().remove(name);
            Ok(())
        }
    }

    fn host() -> (Arc<MailHost>, TestPlatform) {
        let platform = TestPlatform {
            dir: Arc::new(tempfile::tempdir().expect("tempdir")),
            secrets: Arc::default(),
        };
        let used = platform.clone();
        let host = MailHost::new(
            LaunchToken::generate().expect("token"),
            Box::new(move || Ok(Box::new(used.clone()) as Box<dyn MailPlatform>)),
        );
        (Arc::new(host), platform)
    }

    #[tokio::test]
    async fn a_command_without_the_launch_token_is_denied_and_opens_nothing() {
        let (mail, platform) = host();
        for launch in ["", "guess"] {
            let error = Arc::clone(&mail)
                .call(launch, "ListAccounts".into(), json!([]))
                .await
                .expect_err("denied");
            assert_eq!(error.code, "MAIL_DENIED");
        }
        assert!(platform.secrets.lock().unwrap().is_empty());
        assert!(!host::db_path(platform.dir.path()).exists());
    }

    #[tokio::test]
    async fn sign_in_methods_are_explicitly_unsupported() {
        let (mail, platform) = host();
        let launch = mail.token().value().to_string();
        let error = Arc::clone(&mail)
            .call(
                &launch,
                "OAuthLoopbackSignIn".into(),
                json!(["gmail", "{}"]),
            )
            .await
            .expect_err("unsupported");
        assert_eq!(error.code, "MAIL_UNSUPPORTED");
        assert_eq!(error.details["feature"], "oauth");
        assert!(platform.secrets.lock().unwrap().is_empty());
    }

    // The only test of this binary that opens a store: the engine opens one per process.
    #[tokio::test]
    async fn calls_reach_the_dispatcher_and_report_its_error_codes() {
        let (mail, platform) = host();
        let launch = mail.token().value().to_string();
        assert!(!mail.configured().expect("status"));
        let error = Arc::clone(&mail)
            .call(&launch, "NoSuchMethod".into(), json!([]))
            .await
            .expect_err("unknown");
        assert_eq!(error.code, "MAIL_UNKNOWN_METHOD");
        assert!(mail.configured().expect("status"));
        assert!(host::db_path(platform.dir.path()).exists());
        ferryx_mail::host::stop_workers();
    }
}
