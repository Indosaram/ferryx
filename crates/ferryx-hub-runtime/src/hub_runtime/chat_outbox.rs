//! The offline chat outbox: sends a standby could not hand to the lease holder, kept in one
//! owner-only file in the daemon data dir (`<data>/supervisor-chat/chat-outbox.json`), never
//! under the hub dir a checkpoint import replaces, so a queued send survives a takeover. Every
//! read and write goes through `ferryx_foundation::blocking::run_blocking`, and a write replaces the file
//! atomically (`remote::auth::write_private_json`: 0600 temp file, fsync, rename). The outbox is
//! bounded to [`MAX_ENTRIES`] entries and [`MAX_BYTES`] bytes; a send past either bound is refused
//! with `CHAT_OUTBOX_FULL` and nothing is queued.
//!
//! Only a `sendTurn` is queued, and only when the holder could not be reached or no holder is
//! known (`chat_dispatch`); a refusal from the holder is returned as it is. Each entry keeps the
//! caller's `requestId` (or one the standby generated) and the whole send input.
//!
//! Delivery is the daemon-lifetime driver ([`spawn_driver`]): FIFO, one entry at a time, woken by
//! a new enqueue, this machine opening a hub generation (it became the holder, after the
//! checkpoint import), [`wake`], and a 30 s tick, which also picks up a holder link that came
//! back. With a reachable
//! holder the entry is forwarded (`HolderCall::Chat`); on the holder or an unleased daemon it
//! runs on the local hub (`ChatBackend`). An entry leaves only on a definite answer: a result
//! (completed or error) removes it, a 4xx refusal such as `thread not found` marks it `failed`
//! with `lastError` and it stays until the owner discards it; anything else (holder unreachable,
//! not the holder any more, turn still running, outdated holder, hub not open) keeps it queued
//! and ends the pass, so a later entry never overtakes an earlier one.
//!
//! Because the holder runs one `requestId` at most once and replays the stored answer on a
//! repeat, a send whose answer was lost **is** sent again. That is the deliberate exception to
//! `holder_forward`'s "a lost answer is never sent again": the repeat costs nothing on the holder.
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::Duration;

use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{
    self, ChatCaller, ChatEvent, ChatOp, OutboxEntry, OutboxList, OutboxState,
};
use ferryx_hub::supervisor_chat::SendTurnInput;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::chat_dispatch::ChatRoute;
use super::holder_forward::HolderCall;
use crate::remote::state::RemoteGatewayState;

/// Most entries the outbox holds.
pub const MAX_ENTRIES: usize = 200;
/// Largest the outbox file may grow, in bytes as written.
pub const MAX_BYTES: usize = 1024 * 1024;
/// How often the driver tries again without another wake.
const TICK: Duration = Duration::from_secs(30);

const DIR_NAME: &str = "supervisor-chat";
const FILE_NAME: &str = "chat-outbox.json";
const FILE_VERSION: u32 = 1;

/// One queued send: the entry every surface lists and the whole input it is resent with.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    entry: OutboxEntry,
    input: SendTurnInput,
}

impl Record {
    fn op(&self) -> ChatOp {
        let mut input = self.input.clone();
        input.request_id = Some(self.entry.request_id.clone());
        ChatOp::SendTurn {
            thread_id: self.entry.thread_id.clone(),
            input,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutboxFile {
    version: u32,
    #[serde(default)]
    records: Vec<Record>,
}

/// How many entries wait and how many were refused for good.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub queued: u32,
    pub failed: u32,
}

impl Counts {
    fn of(records: &[Record]) -> Self {
        let mut counts = Self::default();
        for record in records {
            match record.entry.state {
                OutboxState::Queued => counts.queued += 1,
                OutboxState::Failed => counts.failed += 1,
            }
        }
        counts
    }

    pub fn event(self, machine_id: &str) -> ChatEvent {
        ChatEvent::OutboxChanged {
            machine_id: machine_id.to_owned(),
            queued: self.queued,
            failed: self.failed,
        }
    }
}

/// Whether a send was queued now or was already waiting under the same `requestId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Added(Counts),
    AlreadyQueued,
}

/// The outbox file and the driver's wake signal.
pub struct Outbox {
    path: PathBuf,
    /// Serializes this process's read-modify-write cycles (the file lock covers other processes).
    guard: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
}

fn storage_failure(message: impl std::fmt::Display) -> RequestFailure {
    RequestFailure::new("STORAGE", format!("the chat outbox: {message}"))
}

fn read_file(path: &Path) -> Result<OutboxFile, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(OutboxFile::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _lock = crate::remote::auth::lock_private_json(path)?;
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write as _;
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

impl Outbox {
    /// An outbox stored at `path`.
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            guard: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wakes the driver; a wake with no driver waiting is kept for its next wait.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    async fn woken(&self) {
        self.wake.notified().await;
    }

    async fn load(&self) -> Result<Vec<Record>, RequestFailure> {
        let path = self.path.clone();
        let file = ferryx_foundation::blocking::run_blocking(move || {
            read_file(&path).map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| storage_failure(error.message))?;
        Ok(file.records)
    }

    async fn store_bytes(&self, bytes: Vec<u8>) -> Result<(), RequestFailure> {
        let path = self.path.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            write_private_bytes(&path, &bytes)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| storage_failure(error.message))
    }

    async fn store(&self, records: Vec<Record>) -> Result<(), RequestFailure> {
        let path = self.path.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let file = OutboxFile {
                version: FILE_VERSION,
                records,
            };
            crate::remote::auth::write_private_json(&path, &file)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| storage_failure(error.message))
    }

    /// The entries in delivery order.
    pub async fn entries(&self) -> Result<Vec<OutboxEntry>, RequestFailure> {
        let _serial = self.guard.lock().await;
        Ok(self
            .load()
            .await?
            .into_iter()
            .map(|record| record.entry)
            .collect())
    }

    /// Whether a send to `thread_id` still waits, so a new one must queue behind it.
    async fn waits_for(&self, thread_id: &str) -> Result<bool, RequestFailure> {
        let _serial = self.guard.lock().await;
        Ok(self.load().await?.iter().any(|record| {
            record.entry.state == OutboxState::Queued && record.entry.thread_id == thread_id
        }))
    }

    /// Queues one send. A `requestId` already in the outbox is not queued twice.
    async fn enqueue(&self, record: Record) -> Result<Enqueued, RequestFailure> {
        let _serial = self.guard.lock().await;
        let mut records = self.load().await?;
        if records
            .iter()
            .any(|known| known.entry.request_id == record.entry.request_id)
        {
            return Ok(Enqueued::AlreadyQueued);
        }
        records.push(record);
        if records.len() > MAX_ENTRIES {
            return Err(full(format!(
                "the chat outbox holds {MAX_ENTRIES} sends already"
            )));
        }
        let counts = Counts::of(&records);
        let bytes = serde_json::to_vec_pretty(&OutboxFile {
            version: FILE_VERSION,
            records,
        })
        .map_err(storage_failure)?;
        if bytes.len() > MAX_BYTES {
            return Err(full(format!(
                "the chat outbox would grow past {MAX_BYTES} bytes"
            )));
        }
        self.store_bytes(bytes).await?;
        Ok(Enqueued::Added(counts))
    }

    /// Drops one entry; `None` when there was none by that `requestId`.
    pub async fn discard(&self, request_id: &str) -> Result<Option<Counts>, RequestFailure> {
        let _serial = self.guard.lock().await;
        let mut records = self.load().await?;
        let before = records.len();
        records.retain(|record| record.entry.request_id != request_id);
        if records.len() == before {
            return Ok(None);
        }
        let counts = Counts::of(&records);
        self.store(records).await?;
        Ok(Some(counts))
    }

    /// The first entry still waiting for delivery.
    async fn head(&self) -> Result<Option<Record>, RequestFailure> {
        let _serial = self.guard.lock().await;
        Ok(self
            .load()
            .await?
            .into_iter()
            .find(|record| record.entry.state == OutboxState::Queued))
    }

    /// Applies `change` to the entry `request_id` (or removes it with `None`); `None` when the
    /// entry is gone (discarded meanwhile) or nothing changed.
    async fn settle(
        &self,
        request_id: &str,
        change: Option<(OutboxState, Option<String>)>,
    ) -> Result<Option<Counts>, RequestFailure> {
        let _serial = self.guard.lock().await;
        let mut records = self.load().await?;
        let Some(index) = records
            .iter()
            .position(|record| record.entry.request_id == request_id)
        else {
            return Ok(None);
        };
        match change {
            None => {
                records.remove(index);
            }
            Some((state, last_error)) => {
                let entry = &mut records[index].entry;
                if entry.state == state && entry.last_error == last_error {
                    return Ok(None);
                }
                entry.state = state;
                entry.last_error = last_error;
            }
        }
        let counts = Counts::of(&records);
        self.store(records).await?;
        Ok(Some(counts))
    }
}

fn full(message: String) -> RequestFailure {
    RequestFailure::new(ops::CHAT_OUTBOX_FULL, message)
}

/// `<data>/supervisor-chat/chat-outbox.json` (or `chat-outbox-<bot>.json` for non-default
/// bots), outside each bot's hub dir (`ferryx_hub::supervisor_home`).
fn daemon_path_for(bot: &ferryx_hub::supervisor_home::SupervisorId) -> Option<PathBuf> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| path_in_for(&dir, bot))
}

#[cfg_attr(not(test), allow(dead_code))]
fn path_in(data_dir: &Path) -> PathBuf {
    path_in_for(
        data_dir,
        &ferryx_hub::supervisor_home::SupervisorId::default(),
    )
}

fn path_in_for(data_dir: &Path, bot: &ferryx_hub::supervisor_home::SupervisorId) -> PathBuf {
    let name = if bot.is_default() {
        FILE_NAME.to_owned()
    } else {
        format!("chat-outbox-{}.json", bot.as_str())
    };
    data_dir.join(DIR_NAME).join(name)
}

/// This daemon's outbox for `bot`; `None` when no data dir can be named.
#[cfg(not(any(test, feature = "test-support")))]
pub fn daemon_outbox_for(
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> Option<&'static Outbox> {
    static OUTBOXES: std::sync::Mutex<Option<std::collections::HashMap<String, &'static Outbox>>> =
        std::sync::Mutex::new(None);
    let mut guard = OUTBOXES.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if let Some(existing) = map.get(bot.as_str()) {
        return Some(*existing);
    }
    let path = daemon_path_for(bot)?;
    let outbox: &'static Outbox = Box::leak(Box::new(Outbox::at(path)));
    map.insert(bot.as_str().to_owned(), outbox);
    Some(outbox)
}

/// This daemon's outbox for the currently hosted bot; `None` when unhosted or no data dir.
pub fn daemon_outbox() -> Option<&'static Outbox> {
    let bot = super::hosted_state().bot()?.clone();
    daemon_outbox_for(&bot)
}

/// Under `cfg(test)` each test thread has its own per-bot outbox in a fresh temp dir, so a
/// test that reaches `chat_dispatch::handle` never writes the real data dir.
#[cfg(any(test, feature = "test-support"))]
pub fn daemon_outbox_for(
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> Option<&'static Outbox> {
    thread_local! {
        static OUTBOXES: std::cell::RefCell<std::collections::HashMap<String, &'static Outbox>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    Some(OUTBOXES.with(|map| {
        let mut map = map.borrow_mut();
        if let Some(existing) = map.get(bot.as_str()) {
            return *existing;
        }
        let suffix = if bot.is_default() {
            FILE_NAME.to_owned()
        } else {
            format!("chat-outbox-{}.json", bot.as_str())
        };
        let outbox: &'static Outbox = Box::leak(Box::new(Outbox::at(
            std::env::temp_dir()
                .join(format!(
                    "ferryx-chat-outbox-{}",
                    uuid::Uuid::new_v4().simple()
                ))
                .join(suffix),
        )));
        map.insert(bot.as_str().to_owned(), outbox);
        outbox
    }))
}

/// Wakes this daemon's outbox driver (a new holder generation, a holder link that came up).
pub fn wake() {
    if let Some(outbox) = daemon_outbox() {
        outbox.wake();
    }
}

/// Queues `op` (a `sendTurn` whose `requestId` is set) and answers `DeferredTurn::Queued`.
pub async fn queue(
    route: &ChatRoute<'_>,
    op: ChatOp,
    holder_machine_id: Option<String>,
    reason: &str,
) -> Result<Value, RequestFailure> {
    let ChatOp::SendTurn { thread_id, input } = op else {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "only a sendTurn is queued in the chat outbox",
        ));
    };
    // Images would overrun the outbox's byte bound and sit on disk as base64: refused instead.
    if !input.attachments.is_empty() {
        return Err(RequestFailure::new(
            ops::CHAT_ATTACHMENTS_NOT_QUEUEABLE,
            "images are not queued while the supervisor holder is unreachable",
        ));
    }
    let Some(request_id) = input.request_id.clone() else {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "a queued sendTurn needs its requestId",
        ));
    };
    let record = Record {
        entry: OutboxEntry {
            request_id: request_id.clone(),
            thread_id,
            prompt: input.prompt.clone(),
            harness_id: input.harness_id.clone(),
            model_override: input.model_override.clone(),
            permission_override: input.permission_override,
            origin_machine_id: route.machine_id.clone(),
            created_at: ferryx_hub::storage::now_rfc3339(),
            state: OutboxState::Queued,
            last_error: None,
        },
        input,
    };
    if let Enqueued::Added(counts) = route.outbox.enqueue(record).await? {
        (route.events)(counts.event(&route.machine_id));
    }
    route.outbox.wake();
    serde_json::to_value(ops::DeferredTurn::Queued {
        request_id,
        holder_machine_id,
        reason: reason.to_owned(),
    })
    .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))
}

/// Whether a `sendTurn` must wait behind an earlier queued send to the same thread.
pub async fn waits_for(route: &ChatRoute<'_>, thread_id: &str) -> Result<bool, RequestFailure> {
    route.outbox.waits_for(thread_id).await
}

/// `outboxList` and `outboxDiscard`, answered by this daemon on every role.
pub async fn serve(route: &ChatRoute<'_>, op: ChatOp) -> Result<Value, RequestFailure> {
    match op {
        ChatOp::OutboxList {} => {
            let entries = route.outbox.entries().await?;
            serde_json::to_value(OutboxList {
                machine_id: route.machine_id.clone(),
                entries,
            })
            .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))
        }
        ChatOp::OutboxDiscard { request_id } => {
            let discarded = route.outbox.discard(&request_id).await?;
            if let Some(counts) = discarded {
                (route.events)(counts.event(&route.machine_id));
            }
            Ok(json!({ "discarded": discarded.is_some(), "requestId": request_id }))
        }
        other => Err(RequestFailure::new(
            "INVALID_REQUEST",
            format!("{} is not an outbox op", other.name()),
        )),
    }
}

tokio::task_local! {
    /// The bot a delivery pass is bound to: its outbox, holder stamp and generation.
    static BOUND_BOT: ferryx_hub::supervisor_home::SupervisorId;
}

/// The bot the current delivery pass is bound to, `None` outside one.
pub fn bound_bot() -> Option<ferryx_hub::supervisor_home::SupervisorId> {
    BOUND_BOT.try_with(Clone::clone).ok()
}

/// Whether the bound bot (if any) is still actively served by this machine.
pub fn bound_bot_is_hosted() -> bool {
    bound_bot().is_none_or(|bot| super::is_bot_served(&bot))
}

/// [`drain`] of `bot`'s outbox, stopping as soon as `bot` is no longer hosted.
pub async fn drain_for(
    route: &ChatRoute<'_>,
    bot: ferryx_hub::supervisor_home::SupervisorId,
) -> Result<Vec<(String, Delivery)>, RequestFailure> {
    BOUND_BOT.scope(bot, drain(route)).await
}

/// A refusal that says nothing about the send itself: the holder could not take it now.
fn transient(failure: &RequestFailure) -> bool {
    if failure.code == ferryx_hub::holder::SUPERVISOR_HOLDER_UNREACHABLE {
        return false;
    }
    matches!(
        failure.code.as_str(),
        "SUPERVISOR_UNAVAILABLE"
            | "INVENTORY_INCOMPLETE"
            | ops::SUPERVISOR_STANDBY
            | ops::TURN_IN_PROGRESS
            // The holder switched bots: the send waits for the bot's new holder, one try per pass.
            | ferryx_hub::holder::SUPERVISOR_NOT_HOSTED
            | ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED
            | ferryx_hub::holder::SUPERVISOR_HOLDER_REPAIR_REQUIRED
            | ferryx_hub::supervisor::request::MEMORY_UNAVAILABLE
    ) || failure.status >= 500
}

/// What one delivery attempt did to its entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// A definite answer: the entry left the outbox.
    Delivered,
    /// A definite refusal: the entry is `failed` with this error.
    Failed(String),
    /// Not delivered now; the pass stops here.
    Waiting(String),
}

async fn attempt(route: &ChatRoute<'_>, record: &Record) -> Result<Value, RequestFailure> {
    match route.holder.holder() {
        None => route.chat.run(record.op(), ChatCaller::Owner).await,
        Some(holder) if holder.machine_id.is_none() => Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "no supervisor holder is known",
        )),
        Some(_) => route.holder.send(HolderCall::Chat(record.op())).await,
    }
}

/// One delivery pass: entries in order until the outbox is empty of queued sends or one could
/// not be delivered now. Returns what happened to each entry it tried.
pub async fn drain(route: &ChatRoute<'_>) -> Result<Vec<(String, Delivery)>, RequestFailure> {
    let mut done = Vec::new();
    while bound_bot_is_hosted() {
        let Some(record) = route.outbox.head().await? else {
            break;
        };
        let request_id = record.entry.request_id.clone();
        let answer = attempt(route, &record).await;
        if let (Err(failure), Some(bot)) = (&answer, bound_bot()) {
            super::HOLDER_LOOKUP.note_refusal(&bot, &failure.code);
        }
        let (delivery, change) = match answer {
            Ok(_) => (Delivery::Delivered, None),
            Err(failure) if transient(&failure) => (
                Delivery::Waiting(failure.message.clone()),
                Some((OutboxState::Queued, Some(failure.message))),
            ),
            Err(failure) => (
                Delivery::Failed(failure.message.clone()),
                Some((OutboxState::Failed, Some(failure.message))),
            ),
        };
        if let Some(counts) = route.outbox.settle(&request_id, change).await? {
            (route.events)(counts.event(&route.machine_id));
        }
        let stop = matches!(delivery, Delivery::Waiting(_));
        done.push((request_id, delivery));
        if stop {
            break;
        }
    }
    Ok(done)
}

/// Starts the outbox driver for the daemon's lifetime.
/// The gateway is held weakly and upgraded for one pass at a time, so the driver never keeps a
/// dropped daemon's gateway alive; it ends once the gateway is gone.
pub fn spawn_driver(gateway: Weak<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    ferryx_foundation::task::spawn(async move {
        let Some(default_outbox) =
            daemon_outbox_for(&ferryx_hub::supervisor_home::SupervisorId::default())
        else {
            tracing::warn!("no data directory: queued supervisor chat sends cannot be kept");
            return;
        };
        loop {
            let Some(state) = gateway.upgrade() else {
                return;
            };
            let active_outbox = if let Some(bot) = super::hosted_bot() {
                if let Some(outbox) = daemon_outbox_for(&bot) {
                    let events = |event: ChatEvent| super::chat_events::publish(&state, &event);
                    let machine_id = super::lease_machine_id().await;
                    let route =
                        super::chat_dispatch::ChatRoute::daemon(outbox, machine_id, &events);
                    match drain_for(&route, bot).await {
                        Ok(done) if !done.is_empty() => {
                            tracing::debug!(attempts = done.len(), "supervisor chat outbox pass")
                        }
                        Ok(_) => {}
                        Err(failure) => {
                            tracing::warn!(code = %failure.code, "the supervisor chat outbox could not be read")
                        }
                    }
                    Some(outbox)
                } else {
                    None
                }
            } else {
                None
            };
            drop(state);
            let wake_target = active_outbox.unwrap_or(default_outbox);
            tokio::select! {
                () = wake_target.woken() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    })
}

#[cfg(test)]
#[path = "chat_outbox_tests.rs"]
mod tests;
