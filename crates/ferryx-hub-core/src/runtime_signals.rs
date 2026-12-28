//! Process-wide wake notifiers, log bus, disk sampling, and database path helpers shared
//! between engine, cron, dashboard, readiness, and HTTP modules.
use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};

use serde_json::json;
use sqlx::SqlitePool;

use crate::storage::now_rfc3339;

/// Payload keys recorded while a claimed run is waiting in the busy-retry window.
pub const BUSY_RETRY_CLAIMED_AT_KEY: &str = "busy_retry_claimed_at";
pub const BUSY_RETRY_ATTEMPTS_KEY: &str = "busy_retry_attempts";

pub const SCHEDULER_OWNED_PAYLOAD_KEYS: [&str; 8] = [
    "last_status",
    "last_run_at",
    "last_occurrence",
    "last_error",
    "last_delivery_error",
    "retry_at",
    BUSY_RETRY_CLAIMED_AT_KEY,
    BUSY_RETRY_ATTEMPTS_KEY,
];

/// Shared wakeup for dashboard session WebSockets when messages are added or queued.
pub fn messages_changed() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Wakes open dashboard session WebSockets so newly stored messages stream without waiting.
pub fn notify_messages_changed() {
    messages_changed().notify_waiters();
}

pub fn scheduler_wake() -> &'static tokio::sync::Notify {
    static WAKE: OnceLock<tokio::sync::Notify> = OnceLock::new();
    WAKE.get_or_init(tokio::sync::Notify::new)
}

pub fn poke_scheduler() {
    scheduler_wake().notify_one();
}

/// Raised after each change of what the computers of a bot settle between them, of whichever hub in
/// this process: a stop or a resume, a harness fence, a line for the owner that is delivered. The
/// holder publishes a checkpoint on it, so a computer that takes over knows it too.
static STOP_CHANGES: LazyLock<tokio::sync::watch::Sender<()>> =
    LazyLock::new(|| tokio::sync::watch::channel(()).0);

/// Hears each change of the stop. Subscribe before reading [`crate::control_state::supervisor_stopped`], so a stop said after
/// the read is not missed.
pub fn stop_changes() -> tokio::sync::watch::Receiver<()> {
    STOP_CHANGES.subscribe()
}

/// Tells everything that listens on [`stop_changes`] to read the stop again.
pub fn announce_stop_change() {
    STOP_CHANGES.send_replace(());
}

pub fn log_bus() -> &'static tokio::sync::broadcast::Sender<String> {
    static BUS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    BUS.get_or_init(|| tokio::sync::broadcast::channel(256).0)
}

pub async fn record_log(
    pool: &SqlitePool,
    level: &str,
    message: &str,
) -> std::result::Result<(), sqlx::Error> {
    let at = now_rfc3339();
    let id = sqlx::query("INSERT INTO hub_log(at, level, message) VALUES(?,?,?)")
        .bind(&at)
        .bind(level)
        .bind(message)
        .execute(pool)
        .await?
        .last_insert_rowid();
    let entry = json!({"id": id, "at": at, "level": level, "message": message}).to_string();
    let _ = log_bus().send(entry);
    Ok(())
}

/// `(total_bytes, available_bytes)` of the volume holding `path`.
#[cfg(not(unix))]
pub fn disk_sample(_path: &std::ffi::CStr) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
pub fn disk_sample(path: &std::ffi::CStr) -> Option<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    let rc = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let frsize = stat.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    Some((total, free))
}

pub fn database_path_for(id: &crate::supervisor_home::SupervisorId) -> PathBuf {
    if id.is_default() {
        return default_database_path();
    }
    match crate::hub_env::home_dir() {
        Some(home) => crate::supervisor_home::supervisor_home_in(&home, id).join("hub.sqlite"),
        None => PathBuf::from("ferryx-hub.sqlite"),
    }
}

pub fn default_database_path() -> PathBuf {
    if let Ok(path) = crate::hub_env::var("FERRYX_HUB_DB") {
        return PathBuf::from(path);
    }
    match crate::meta::supervisor::default_state_dir() {
        Some(dir) => dir.join("hub.sqlite"),
        None => PathBuf::from("ferryx-hub.sqlite"),
    }
}

/// The process-wide wake of [`AssistantLoop::serve`]; a nudge with no tick waiting is kept for
/// the next one.
pub static NUDGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Asks the project assistant for a tick now: something a digest reads may have changed.
pub fn nudge() {
    NUDGED.notify_one();
}
