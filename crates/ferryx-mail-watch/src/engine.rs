//! One task per watched mailbox, plus the heartbeat that keeps the relay and the watcher agreed.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ferryx_mail_seal::{open, Credentials, Envelope, Protocol};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;

use crate::imap::Imap;
use crate::keys::{open_record, seal_record, KeyRing, KeyWrapper};
use crate::limits::{self, account_key, Limits};
use crate::net::{resolve_public, security_for, CheckError, DialError, Login, Net};
use crate::policy::{
    compare, Change, Kind, Position, Schedule, COALESCE, EXPIRY_SECS, IDLE_REFRESH,
    NAVER_GIVE_UP_SECS, UNREACHABLE_AFTER_SECS,
};
use crate::providers::{classify, Access};
use crate::relay::{Relay, SignalOutcome, SyncAnswer};
use crate::store::{NewRecord, Record, Store, WatchState};

const HEARTBEAT: Duration = Duration::from_secs(60);
const REPORT_RETRY: Duration = Duration::from_secs(30);
/// Deletions one call acknowledges: about 18 KB of the 64 KiB body the relay accepts.
const ACKS_PER_CALL: usize = 500;
const SIGNAL_RETRY: Duration = Duration::from_secs(5);
const SIGNAL_MAX_RETRY: Duration = Duration::from_secs(5 * 60);
/// A whole check, so a server that drips or floods replies cannot hold a task forever.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The wait before the one retry of a login the server did not answer.
const UNANSWERED_LOGIN_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// Unix seconds.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    })
}

/// What the relay forwards: the phone's envelope and who sent it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Upload {
    pub device_id: String,
    pub mailbox_handle: String,
    pub client_ip: String,
    pub envelope: Envelope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    Disabled,
    RateLimited,
    UnknownKey,
    BadEnvelope,
    StaleVersion,
    Port,
    Address,
    ProviderUnconfirmed,
    ProviderRefused,
    Full,
    Internal,
}

impl Reject {
    pub fn code(self) -> &'static str {
        match self {
            Self::Disabled => "MAIL_WATCH_DISABLED",
            Self::RateLimited => "RATE_LIMITED",
            Self::UnknownKey => "UNKNOWN_KEY",
            Self::BadEnvelope => "BAD_ENVELOPE",
            Self::StaleVersion => "STALE_VERSION",
            Self::Port => "PORT_NOT_ALLOWED",
            Self::Address => "ADDRESS_NOT_ALLOWED",
            Self::ProviderUnconfirmed => "PROVIDER_UNCONFIRMED",
            Self::ProviderRefused => "PROVIDER_REFUSED",
            Self::Full => "MAIL_WATCH_FULL",
            Self::Internal => "MAIL_WATCH_FAILED",
        }
    }
}

pub struct Settings {
    pub max_mailboxes: u64,
    /// The global switch: while this file exists nothing is watched.
    pub disable_file: Option<PathBuf>,
}

pub struct Engine {
    store: Arc<Store>,
    net: Arc<dyn Net>,
    relay: Arc<dyn Relay>,
    keys: KeyRing,
    wrapper: Arc<dyn KeyWrapper>,
    clock: Clock,
    settings: Settings,
    limits: Limits,
    disabled: AtomicBool,
    /// Serializes registration, deletion and the global switch.
    changes: tokio::sync::Mutex<()>,
    tasks: Mutex<HashMap<String, AbortHandle>>,
    /// Client address of each registration of this run, for counting login failures.
    clients: Mutex<HashMap<String, String>>,
    acks: Mutex<Vec<String>>,
    missing: Mutex<HashSet<String>>,
    dirty: Notify,
}

/// Whether a stored record still has a password that may be tried.
fn resumable(record: &Record) -> bool {
    record.has_credentials && matches!(record.state, WatchState::Active | WatchState::Unreachable)
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| error.to_string())?
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        net: Arc<dyn Net>,
        relay: Arc<dyn Relay>,
        keys: KeyRing,
        wrapper: Arc<dyn KeyWrapper>,
        clock: Clock,
        settings: Settings,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            net,
            relay,
            keys,
            wrapper,
            clock,
            settings,
            limits: Limits::default(),
            // Until the switch is first read, so that records disabled by an earlier run resume
            // when the file was removed while the service was down.
            disabled: AtomicBool::new(true),
            changes: tokio::sync::Mutex::new(()),
            tasks: Mutex::default(),
            clients: Mutex::default(),
            acks: Mutex::default(),
            missing: Mutex::default(),
            dirty: Notify::new(),
        })
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    async fn db<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let store = self.store.clone();
        blocking(move || operation(&store).map_err(|e| e.to_string())).await
    }

    /// Resumes every stored watch from its saved position.
    pub async fn start(self: &Arc<Self>) -> Result<(), String> {
        self.apply_switch().await?;
        let _changes = self.changes.lock().await;
        if !self.disabled.load(Ordering::SeqCst) {
            for record in self.db(Store::list).await? {
                self.spawn(record);
            }
        }
        Ok(())
    }

    /// Ends every watch task.
    pub fn stop(&self) {
        for (_, task) in self.tasks.lock().drain() {
            task.abort();
        }
    }

    /// The heartbeat, expiry and state reports, until the process ends.
    pub async fn run(self: Arc<Self>) {
        let reports = async {
            loop {
                self.flush_reports().await;
                tokio::select! {
                    () = self.dirty.notified() => {}
                    () = tokio::time::sleep(REPORT_RETRY) => {}
                }
            }
        };
        let heartbeats = async {
            let mut tick = tokio::time::interval(HEARTBEAT);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = self.apply_switch().await {
                    tracing::warn!("mail watch switch: {error}");
                }
                if let Err(error) = self.sync_once().await {
                    tracing::warn!("mail watch heartbeat: {error}");
                }
                if let Err(error) = self.expire().await {
                    tracing::warn!("mail watch expiry: {error}");
                }
            }
        };
        tokio::join!(reports, heartbeats);
    }

    fn spawn(self: &Arc<Self>, record: Record) {
        if !resumable(&record) {
            return;
        }
        let handle = record.handle.clone();
        let engine = self.clone();
        let task = tokio::spawn(engine.supervise(record));
        if let Some(old) = self.tasks.lock().insert(handle, task.abort_handle()) {
            old.abort();
        }
    }

    /// Runs the watch and starts it again from the stored record after a database fault, which
    /// would otherwise leave an active mailbox unwatched until the next restart.
    async fn supervise(self: Arc<Self>, mut record: Record) {
        loop {
            let (handle, version) = (record.handle.clone(), record.version);
            let Err(error) = self.watch(record).await else {
                return;
            };
            tracing::warn!("mail watch task failed: {error}");
            record = loop {
                tokio::time::sleep(REPORT_RETRY).await;
                let looked_up = handle.clone();
                match self.db(move |store| store.load(&looked_up)).await {
                    Ok(Some(next)) if next.version == version && resumable(&next) => break next,
                    Ok(_) => return,
                    Err(error) => tracing::warn!("mail watch record: {error}"),
                }
            };
        }
    }

    fn stop_task(&self, handle: &str) {
        if let Some(task) = self.tasks.lock().remove(handle) {
            task.abort();
        }
    }

    pub async fn register(self: &Arc<Self>, upload: Upload) -> Result<(), Reject> {
        let internal = |error: String| {
            tracing::warn!("mail watch registration: {error}");
            Reject::Internal
        };
        if self.disabled.load(Ordering::SeqCst) {
            return Err(Reject::Disabled);
        }
        let now = self.now();
        let device = format!("device:{}", upload.device_id);
        let ip = format!("ip:{}", upload.client_ip);
        let allowed = [
            (
                format!("register-{device}"),
                limits::REGISTRATIONS_PER_DEVICE,
            ),
            (format!("register-{ip}"), limits::REGISTRATIONS_PER_IP),
            (device.clone(), limits::FAILURES_PER_DEVICE),
            (ip.clone(), limits::FAILURES_PER_IP),
        ]
        .iter()
        .all(|(key, limit)| self.limits.allows(key, *limit, now));
        if !allowed {
            return Err(Reject::RateLimited);
        }
        self.limits.record(&format!("register-{device}"), now);
        self.limits.record(&format!("register-{ip}"), now);

        let private_key = self
            .keys
            .get(&upload.envelope.key_id)
            .ok_or(Reject::UnknownKey)?;
        let credentials = open(
            private_key,
            &upload.device_id,
            &upload.mailbox_handle,
            &upload.envelope,
        )
        .map_err(|_| Reject::BadEnvelope)?;
        let handle = upload.mailbox_handle.clone();
        let version = upload.envelope.version;
        if security_for(credentials.protocol, credentials.port).is_none() {
            return Err(Reject::Port);
        }
        let host = credentials.host.as_str();
        if host.is_empty() || host.len() > 253 || !host.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Reject::Address);
        }
        let account = account_key(host, &credentials.username);
        // A login is judged only after registration answered, so uploads for one account are
        // capped too; otherwise guesses sent together would all pass the failure limit.
        let registrations = format!("register-{account}");
        if !self
            .limits
            .allows(&account, limits::FAILURES_PER_ACCOUNT, now)
            || !self
                .limits
                .allows(&registrations, limits::REGISTRATIONS_PER_ACCOUNT, now)
        {
            return Err(Reject::RateLimited);
        }
        self.limits.record(&registrations, now);
        // The name lookups run before the lock: a slow name server of one upload must not hold up
        // deletions and other registrations.
        let verdict = classify(self.net.as_ref(), host)
            .await
            .map_err(|_| Reject::Address)?;
        match verdict.access {
            Access::Allowed => {}
            Access::Unconfirmed => return Err(Reject::ProviderUnconfirmed),
            Access::Refused => return Err(Reject::ProviderRefused),
        }
        if let Err(error) = resolve_public(self.net.as_ref(), host).await {
            if matches!(error, DialError::Address) {
                self.limits.record(&device, now);
                self.limits.record(&ip, now);
            }
            return Err(Reject::Address);
        }

        // Sealed before the lock as well: a slow key service must not hold up deletions, heartbeats
        // or the global switch.
        let protocol = credentials.protocol;
        let wrapper = self.wrapper.clone();
        let sealed_handle = handle.clone();
        let secret = blocking(move || {
            seal_record(wrapper.as_ref(), &sealed_handle, &credentials).map_err(|e| e.to_string())
        })
        .await
        .map_err(internal)?;
        let new = NewRecord {
            handle,
            device_id: upload.device_id,
            version,
            protocol,
            naver: verdict.naver,
            now,
            secret,
        };
        // A task of its own, because the relay may stop waiting: a record stored without starting
        // its watch would stay unwatched.
        let stored = self.clone().store_upload(new, upload.client_ip);
        tokio::spawn(stored)
            .await
            .map_err(|error| internal(error.to_string()))?
    }

    /// The last step of a registration. The version is checked in the lock that stores it, so an
    /// older upload never replaces a newer one, whichever was sealed first. The running watch ends
    /// only once its successor is stored.
    async fn store_upload(
        self: Arc<Self>,
        new: NewRecord,
        client_ip: String,
    ) -> Result<(), Reject> {
        let _changes = self.changes.lock().await;
        if self.disabled.load(Ordering::SeqCst) {
            return Err(Reject::Disabled);
        }
        let max_mailboxes = self.settings.max_mailboxes;
        let record = self
            .db(move |store| {
                if new.version <= store.highest_version(&new.handle)?
                    || new.version > i64::MAX as u64
                {
                    return Ok(Err(Reject::StaleVersion));
                }
                if store.load(&new.handle)?.is_none() && store.count()? >= max_mailboxes {
                    return Ok(Err(Reject::Full));
                }
                store.put(&new).map(Ok)
            })
            .await
            .map_err(|error| {
                tracing::warn!("mail watch registration: {error}");
                Reject::Internal
            })??;
        self.clients.lock().insert(record.handle.clone(), client_ip);
        self.missing.lock().remove(&record.handle);
        self.spawn(record);
        Ok(())
    }

    async fn forget(&self, handle: &str) -> Result<(), String> {
        self.stop_task(handle);
        self.clients.lock().remove(handle);
        let handle = handle.to_string();
        self.db(move |store| store.delete(&handle)).await
    }

    /// One heartbeat: acknowledge, delete what the relay deleted, take over its check-ins and
    /// notice where its view of a mailbox differs. Repeated until every deletion is done and
    /// acknowledged, because one call carries only a part of a long list.
    pub async fn sync_once(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        loop {
            let sent: Vec<String> = self
                .acks
                .lock()
                .iter()
                .take(ACKS_PER_CALL)
                .cloned()
                .collect();
            let mut answer = self.relay.sync(&sent).await.map_err(|e| e.to_string())?;
            self.acks.lock().retain(|id| !sent.contains(id));
            // One listed again is done already: its acknowledgement is still due, or was lost and
            // is repeated by the next heartbeat.
            answer
                .deletions
                .retain(|deletion| seen.insert(deletion.deletion_id.clone()));
            self.apply(answer).await?;
            if self.acks.lock().is_empty() {
                return Ok(());
            }
        }
    }

    async fn apply(&self, answer: SyncAnswer) -> Result<(), String> {
        let _changes = self.changes.lock().await;
        let mut done = Vec::new();
        for deletion in &answer.deletions {
            self.stop_task(&deletion.mailbox_handle);
            self.clients.lock().remove(&deletion.mailbox_handle);
            self.missing.lock().remove(&deletion.mailbox_handle);
            done.push(deletion.deletion_id.clone());
        }
        let missing = self.db(move |store| store.apply(&answer)).await?;
        self.missing.lock().extend(missing);
        self.acks.lock().extend(done);
        self.dirty.notify_one();
        Ok(())
    }

    /// Sends every state the relay has not accepted yet.
    pub async fn flush_reports(&self) {
        let missing: Vec<String> = self.missing.lock().iter().cloned().collect();
        for handle in missing {
            if self.relay.report(&handle, "missing").await.is_ok() {
                self.missing.lock().remove(&handle);
            }
        }
        let Ok(dirty) = self.db(Store::dirty).await else {
            return;
        };
        for (handle, state) in dirty {
            if self.relay.report(&handle, state.as_str()).await.is_ok() {
                if let Err(error) = self.db(move |store| store.reported(&handle, state)).await {
                    tracing::warn!("mail watch report: {error}");
                }
            }
        }
    }

    /// Mailbox counts by state and the global switch, in the Prometheus text format. No handle,
    /// device, host or user name is part of them.
    pub async fn metrics_text(&self) -> Result<String, String> {
        let records = self.db(Store::list).await?;
        let mut lines = vec![
            "# HELP ferryx_mail_watch_mailboxes Stored mailboxes by watch state.".to_string(),
            "# TYPE ferryx_mail_watch_mailboxes gauge".to_string(),
        ];
        for state in WatchState::ALL {
            let count = records.iter().filter(|r| r.state == state).count();
            lines.push(format!(
                "ferryx_mail_watch_mailboxes{{state=\"{}\"}} {count}",
                state.as_str()
            ));
        }
        lines.push("# HELP ferryx_mail_watch_disabled 1 while the global switch is set.".into());
        lines.push("# TYPE ferryx_mail_watch_disabled gauge".into());
        lines.push(format!(
            "ferryx_mail_watch_disabled {}",
            u8::from(self.disabled.load(Ordering::SeqCst))
        ));
        lines.push(
            "# HELP ferryx_mail_watch_unreported_states State changes the relay has not accepted."
                .into(),
        );
        lines.push("# TYPE ferryx_mail_watch_unreported_states gauge".into());
        let unreported = self.db(Store::dirty).await?.len();
        lines.push(format!("ferryx_mail_watch_unreported_states {unreported}"));
        Ok(lines.join("\n") + "\n")
    }

    /// Deletes records the relay has not checked in for 30 days.
    pub async fn expire(&self) -> Result<(), String> {
        let _changes = self.changes.lock().await;
        let cutoff = self.now().saturating_sub(EXPIRY_SECS);
        for record in self.db(Store::list).await? {
            if record.last_checkin < cutoff {
                self.forget(&record.handle).await?;
            }
        }
        Ok(())
    }

    pub async fn apply_switch(self: &Arc<Self>) -> Result<(), String> {
        let file = self.settings.disable_file.clone();
        let off = blocking(move || Ok(file.is_some_and(|f| f.exists()))).await?;
        let _changes = self.changes.lock().await;
        let was_off = self.disabled.swap(off, Ordering::SeqCst);
        if off {
            self.stop();
        }
        if off || was_off {
            let (from, to): (&[WatchState], WatchState) = if off {
                (
                    &[WatchState::Active, WatchState::Unreachable],
                    WatchState::Disabled,
                )
            } else {
                (&[WatchState::Disabled], WatchState::Active)
            };
            for mut record in self.db(Store::list).await? {
                if record.has_credentials && from.contains(&record.state) {
                    self.set_state(&record, to).await?;
                    record.state = to;
                    self.spawn(record);
                }
            }
        }
        Ok(())
    }

    async fn set_state(&self, record: &Record, state: WatchState) -> Result<(), String> {
        let (handle, version) = (record.handle.clone(), record.version);
        if self
            .db(move |store| store.set_state(&handle, version, state))
            .await?
        {
            self.dirty.notify_one();
        }
        Ok(())
    }

    /// Stops watching for good: the password is discarded so nothing can try it again. Retried
    /// here, because ending the task with the password still stored would let it be tried again.
    async fn give_up(&self, record: &Record, state: WatchState) {
        loop {
            let (handle, version) = (record.handle.clone(), record.version);
            let done = match self
                .db(move |store| store.discard_credentials(&handle, version))
                .await
            {
                Ok(()) => self.set_state(record, state).await,
                Err(error) => Err(error),
            };
            match done {
                Ok(()) => return,
                Err(error) => tracing::warn!("mail watch stop: {error}"),
            }
            tokio::time::sleep(REPORT_RETRY).await;
        }
    }

    async fn set_unanswered_at(&self, record: &Record, at: Option<u64>) -> Result<(), String> {
        let (handle, version) = (record.handle.clone(), record.version);
        self.db(move |store| store.set_unanswered_at(&handle, version, at))
            .await
    }

    /// The relay has no such mailbox or device any more, so its password is not kept either.
    async fn drop_gone(&self, record: &Record) -> Result<(), String> {
        let _changes = self.changes.lock().await;
        self.clients.lock().remove(&record.handle);
        let (handle, version) = (record.handle.clone(), record.version);
        self.db(move |store| store.delete_version(&handle, version))
            .await
    }

    /// The password, decrypted only for the connection being made. `None`: the watch is gone.
    async fn credentials(&self, record: &Record) -> Result<Option<Credentials>, String> {
        let store = self.store.clone();
        let wrapper = self.wrapper.clone();
        let (handle, version) = (record.handle.clone(), record.version);
        blocking(move || {
            let Some(secret) = store.secret(&handle, version).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            open_record(wrapper.as_ref(), &handle, &secret)
                .map(Some)
                .map_err(|e| e.to_string())
        })
        .await
    }

    fn count_failure(&self, record: &Record, account: Option<&str>) {
        let now = self.now();
        self.limits
            .record(&format!("device:{}", record.device_id), now);
        if let Some(ip) = self.clients.lock().get(&record.handle) {
            self.limits.record(&format!("ip:{ip}"), now);
        }
        if let Some(account) = account {
            self.limits.record(account, now);
        }
    }

    /// One look at the mailbox, over the open IMAP connection when there is one.
    async fn check(
        &self,
        record: &Record,
        session: &mut Option<Imap>,
        account: &mut Option<String>,
        login: &mut Login,
    ) -> Result<Position, CheckError> {
        if let Some(imap) = session {
            return imap.examine().await;
        }
        // A key service or database fault is retried like an outage.
        let credentials = self
            .credentials(record)
            .await
            .map_err(|error| {
                tracing::warn!("mail watch record: {error}");
                CheckError::Unreachable
            })?
            .ok_or(CheckError::Unreachable)?;
        *account = Some(account_key(&credentials.host, &credentials.username));
        let security =
            security_for(credentials.protocol, credentials.port).ok_or(CheckError::Refused)?;
        match credentials.protocol {
            Protocol::Pop3 => {
                crate::pop3::check(self.net.as_ref(), &credentials, security, login).await
            }
            Protocol::Imap => {
                let mut imap =
                    Imap::connect(self.net.as_ref(), &credentials, security, login).await?;
                let position = imap.examine().await?;
                *session = Some(imap);
                Ok(position)
            }
        }
    }

    async fn bounded_check(
        &self,
        record: &Record,
        session: &mut Option<Imap>,
        account: &mut Option<String>,
        login: &mut Login,
    ) -> Result<Position, CheckError> {
        tokio::time::timeout(CHECK_TIMEOUT, self.check(record, session, account, login))
            .await
            .unwrap_or(Err(CheckError::Unreachable))
    }

    /// Retries until APNs or FCM accepted the signal. `false`: there is no one to signal.
    async fn signal(&self, handle: &str) -> bool {
        let mut wait = SIGNAL_RETRY;
        loop {
            match self.relay.signal(handle).await {
                SignalOutcome::Accepted => return true,
                SignalOutcome::Gone => return false,
                SignalOutcome::Retry => tokio::time::sleep(wait).await,
            }
            wait = (wait * 2).min(SIGNAL_MAX_RETRY);
        }
    }

    async fn watch(&self, mut record: Record) -> Result<(), String> {
        let kind = Kind::of(record.protocol, record.naver);
        let mut schedule = Schedule::new(kind);
        let mut session: Option<Imap> = None;
        let mut account = None;
        loop {
            // Also after a restart, which must not bring the retry forward.
            // Not a borrow of `session` across the wait, which would make this task unsendable.
            let retry_of = record.unanswered_at.filter(|_| session.is_none());
            if let Some(at) = retry_of {
                let waited = Duration::from_secs(self.now().saturating_sub(at));
                tokio::time::sleep(UNANSWERED_LOGIN_BACKOFF.saturating_sub(waited)).await;
            }
            let mut login = Login::NotSent;
            let checked = self
                .bounded_check(&record, &mut session, &mut account, &mut login)
                .await;
            if login == Login::Accepted && record.unanswered_at.take().is_some() {
                self.set_unanswered_at(&record, None).await?;
            }
            let mut position = match checked {
                Ok(position) => position,
                Err(CheckError::Rejected) => {
                    self.count_failure(&record, account.as_deref());
                    self.give_up(&record, WatchState::LoginRejected).await;
                    return Ok(());
                }
                // A BYE or a disconnect in answer to the password may be how this server says it
                // is wrong: one more try, then it counts as rejected.
                Err(_) if login == Login::Unanswered => {
                    self.count_failure(&record, account.as_deref());
                    if record.unanswered_at.is_some() {
                        self.give_up(&record, WatchState::LoginRejected).await;
                        return Ok(());
                    }
                    record.unanswered_at = Some(self.now());
                    self.set_unanswered_at(&record, record.unanswered_at)
                        .await?;
                    continue;
                }
                Err(_) => {
                    session = None;
                    let now = self.now();
                    let since = match record.failing_since {
                        Some(since) => since,
                        None => {
                            // A mailbox that never answered counts like a failed login.
                            if record.position.is_none() {
                                self.count_failure(&record, account.as_deref());
                            }
                            record.failing_since = Some(now);
                            let (handle, version) = (record.handle.clone(), record.version);
                            self.db(move |store| {
                                store.set_failing_since(&handle, version, Some(now))
                            })
                            .await?;
                            now
                        }
                    };
                    let failing = now.saturating_sub(since);
                    if kind == Kind::Naver && failing >= NAVER_GIVE_UP_SECS {
                        self.give_up(&record, WatchState::ProviderRefused).await;
                        return Ok(());
                    }
                    if failing >= UNREACHABLE_AFTER_SECS {
                        self.set_state(&record, WatchState::Unreachable).await?;
                    }
                    tokio::time::sleep(schedule.failed()).await;
                    continue;
                }
            };
            schedule.succeeded();
            if record.failing_since.take().is_some() {
                let (handle, version) = (record.handle.clone(), record.version);
                self.db(move |store| store.set_failing_since(&handle, version, None))
                    .await?;
            }
            self.set_state(&record, WatchState::Active).await?;

            let change = compare(record.position.as_ref(), &position);
            if change == Change::Arrived {
                // Naver and POP3 are checked no sooner than their interval.
                if kind == Kind::Imap {
                    tokio::time::sleep(COALESCE).await;
                    // The session is open, so this look sends no password.
                    match self
                        .bounded_check(&record, &mut session, &mut account, &mut Login::NotSent)
                        .await
                    {
                        Ok(later) => position = later,
                        Err(_) => session = None,
                    }
                }
                if !self.signal(&record.handle).await {
                    return self.drop_gone(&record).await;
                }
            }
            // The saved position moves only after the signal was accepted.
            if change != Change::Same {
                record.position = Some(position.clone());
                let (handle, version) = (record.handle.clone(), record.version);
                self.db(move |store| store.set_position(&handle, version, &position))
                    .await?;
            }
            match &mut session {
                Some(imap) if kind.idles() && imap.can_idle() => {
                    // Look again at once after a signal: mail may have arrived while it was sent.
                    if change != Change::Arrived && imap.idle(IDLE_REFRESH).await.is_err() {
                        session = None;
                        tokio::time::sleep(schedule.failed()).await;
                    }
                }
                _ => tokio::time::sleep(schedule.poll()).await,
            }
        }
    }
}
