//! Supervisor checkpoints between machines (plan todo 8): the local checkpoint store, the
//! promotion state a standby's lease client presents and status reads, and the move.
//!
//! A checkpoint is the archive [`ferryx_hub::checkpoint::export`] writes; its id is the sha256
//! of the compressed bytes. Standbys keep the newest [`KEEP_NEWEST`] under
//! `<data>/supervisor-checkpoint/<id>.tar.zst` (owner-only). The relay is the single writer of
//! the lease: a standby only ever asks, presenting its newest checkpoint id, and the relay's
//! checkpoint rule decides; a forced takeover is only ever an explicit person's request.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH;
use crate::remote::protocol::{SupervisorLeaseAck, SupervisorLeaseOutcome};
use crate::supervisor_takeover::{self as takeover, Step, Takeover};
pub use ferryx_hub::checkpoint_import::ImportKind;

/// Directory under the remote data dir holding the checkpoints.
pub const CHECKPOINT_DIR: &str = "supervisor-checkpoint";
/// Archive suffix of a stored checkpoint.
pub const CHECKPOINT_SUFFIX: &str = ".tar.zst";
/// Checkpoints a machine keeps.
pub const KEEP_NEWEST: usize = 2;
/// Holder publish cadence.
pub const PUBLISH_EVERY: std::time::Duration = std::time::Duration::from_secs(300);
/// Response header naming the id of the checkpoint `GET /api/v1/supervisor/checkpoint` serves.
pub const CHECKPOINT_ID_HEADER: &str = "x-ferryx-checkpoint-id";
/// A move would lose changes: only an explicit `force` may take over.
pub const SUPERVISOR_FORCE_REQUIRED: &str = "SUPERVISOR_FORCE_REQUIRED";
/// The relay's refusal while a move's reservation keeps a free lease for another machine.
pub const LEASE_RESERVED: &str = "LEASE_RESERVED";
pub const INDEX_FILE: &str = "index.json";
/// The agent that runs the supervisor's conversation, as `agent_detect::registry` names it: the
/// retained engine is the `mhc` binary, and `mhc` is `maho`'s command name
/// (`registry::by_id("maho")`), not omo's.
const SUPERVISOR_CONVERSATION_AGENT: &str = "maho";
/// The `agent_detect` manifest id that answers for that agent's conversation.
///
/// `maho` is deliberately absent from `SHIPPED_MANIFESTS`: it runs omo's TUI, so omo's manifest is
/// the one that describes those screens (`registry.rs`, module doc: "an agent that runs another
/// agent's TUI (maho runs omo's) is detected by that manifest instead of by a duplicated one").
/// Both restore gates resolve a provider id against the manifests, so recording the registry id
/// would make every archive name a provider no manifest answers to - a gate that fires for the
/// wrong reason. The manifest id is the vocabulary the gates and the capability table share.
const SUPERVISOR_CONVERSATION_PROVIDER: &str = "omo";

/// The provider conversation a checkpoint of *this* hub belongs to, as the exporter can see it.
///
/// The archive records this so a later restore can refuse when that provider cannot rewind its
/// conversation (T4's gate, both halves). A checkpoint is a snapshot of the supervisor hub, and
/// the conversation a filesystem restore cannot put back in step is the retained engine's: the
/// supervisor's own turns are the only long-lived conversation the hub owns.
///
/// This function is what makes the field real. `ferryx-hub` cannot name a provider at all (it has
/// no `agent_detect` dependency), which is why `ExportRequest::provider` defaulted to `None` and
/// why both gates only ever saw `null` from a real archive. Resolving here, where the manifests
/// live, is the only place the answer exists.
///
/// `rollback_conversation` is the manifest's own declaration, never an assumption: every shipped
/// manifest declares nothing (T3), so this is `false` today, and it becomes `true` only when a
/// provider measures and declares the capability. `None` when no manifest answers to the id,
/// which would be a build defect, not a runtime condition: a caller then records nothing rather
/// than naming a provider the gates cannot resolve.
pub fn supervisor_conversation_provider() -> Option<ferryx_hub::checkpoint::ProviderCoordinates> {
    // The registry is the agent-identity table: an id it does not know names no agent, so there
    // is no conversation to record and nothing the gates could resolve.
    crate::agent_detect::registry::by_id(SUPERVISOR_CONVERSATION_AGENT)?;
    let adapter = crate::agent_detect::provider_adapter(SUPERVISOR_CONVERSATION_PROVIDER)?;
    Some(ferryx_hub::checkpoint::ProviderCoordinates {
        id: adapter.id.clone(),
        rollback_conversation: adapter
            .supports(crate::agent_detect::ProviderCapability::RollbackConversation),
    })
}

/// The hosted bot's checkpoint store ([`checkpoint_dir_for`]), `None` when the hosted bot
/// has not been resolved, this machine hosts no bot, settings are unreadable, or the data dir
/// cannot be resolved.
pub fn checkpoint_dir() -> Option<PathBuf> {
    checkpoint_dir_with(crate::remote::auth::canonical_remote_dir().as_deref())
}

pub fn checkpoint_dir_with(remote_dir: Option<&Path>) -> Option<PathBuf> {
    let bot = crate::hub_runtime::hosted_bot()?;
    remote_dir.map(|dir| dir.join(checkpoint_dir_name(&bot)))
}

/// Bot `bot`'s checkpoint store: `<data>/supervisor-checkpoint` for `default` (unchanged),
/// `<data>/supervisor-checkpoint-<id>` otherwise. A checkpoint is pulled from and imported
/// into machines hosting the same bot only, so stores of different bots never mix.
pub fn checkpoint_dir_for(bot: &ferryx_hub::supervisor_home::SupervisorId) -> Option<PathBuf> {
    crate::remote::auth::canonical_remote_dir().map(|dir| dir.join(checkpoint_dir_name(bot)))
}

pub fn checkpoint_dir_name(bot: &ferryx_hub::supervisor_home::SupervisorId) -> String {
    if bot.is_default() {
        CHECKPOINT_DIR.to_owned()
    } else {
        format!("{CHECKPOINT_DIR}-{bot}")
    }
}

/// The checkpoint id of an archive: lowercase sha256 hex of its bytes.
pub fn checkpoint_id_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One stored checkpoint; `at` is when this machine stored it (unix seconds). `pulled` marks
/// a copy of another machine's checkpoint (as opposed to this machine's own export).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCheckpoint {
    pub id: String,
    pub at: u64,
    #[serde(default)]
    pub pulled: bool,
}

/// The owner-only checkpoint directory, newest first in its index. Blocking.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    pub dir: PathBuf,
}

impl CheckpointStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}{CHECKPOINT_SUFFIX}"))
    }

    /// The index, newest first. A missing index is empty; an unreadable or corrupt one is
    /// logged and reads as `None`, so [`Self::save`] prunes by listing the archives instead.
    fn read_index(&self) -> Option<Vec<StoredCheckpoint>> {
        let path = self.dir.join(INDEX_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "supervisor checkpoint index not read");
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(index) => Some(index),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "supervisor checkpoint index is corrupt");
                None
            }
        }
    }

    pub fn index(&self) -> Vec<StoredCheckpoint> {
        self.read_index().unwrap_or_default()
    }

    /// Ids of every `<id>.tar.zst` in the directory.
    pub fn archive_ids(&self) -> Vec<String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(%error, dir = %self.dir.display(), "supervisor checkpoint directory not listed");
                return Vec::new();
            }
        };
        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let id = name.strip_suffix(CHECKPOINT_SUFFIX)?;
                valid_id(id).then(|| id.to_owned())
            })
            .collect()
    }

    fn remove_archive(&self, id: &str) {
        let path = self.path_of(id);
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "old supervisor checkpoint not removed");
            }
        }
    }

    pub fn newest(&self) -> Option<StoredCheckpoint> {
        self.index()
            .into_iter()
            .find(|entry| self.path_of(&entry.id).exists())
    }

    pub fn find(&self, id: &str) -> Option<StoredCheckpoint> {
        self.index()
            .into_iter()
            .find(|entry| entry.id == id && self.path_of(id).exists())
    }

    /// Stores `bytes` as checkpoint `id` (refused unless `id` is their sha256), records it as
    /// the newest at `at` and deletes all but the newest [`KEEP_NEWEST`].
    pub fn save(
        &self,
        id: &str,
        bytes: &[u8],
        at: u64,
        pulled: bool,
    ) -> std::io::Result<StoredCheckpoint> {
        if !valid_id(id) || checkpoint_id_of(bytes) != id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the checkpoint does not match its id",
            ));
        }
        // Held until the index is written: a move, a standby pull and a publish may save at once,
        // and each keeps the entries it read.
        let index_path = self.dir.join(INDEX_FILE);
        let lock = crate::remote::auth::lock_private_json(&index_path)?;
        let path = self.path_of(id);
        if !path.exists() {
            let tmp = self
                .dir
                .join(format!(".{id}.{}.partial", uuid::Uuid::new_v4().simple()));
            ferryx_hub::checkpoint_import::write_private_file(&tmp, bytes)?;
            if let Err(error) = std::fs::rename(&tmp, &path) {
                if let Err(remove) = std::fs::remove_file(&tmp) {
                    tracing::warn!(error = %remove, path = %tmp.display(), "partial supervisor checkpoint not removed");
                }
                return Err(error);
            }
        }
        let entry = StoredCheckpoint {
            id: id.to_owned(),
            at,
            pulled,
        };
        let read = self.read_index();
        let corrupt = read.is_none();
        let mut index: Vec<StoredCheckpoint> = read
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.id != id)
            .collect();
        index.insert(0, entry.clone());
        for old in index.split_off(KEEP_NEWEST.min(index.len())) {
            self.remove_archive(&old.id);
        }
        if corrupt {
            // The index is lost: every archive but the one just stored is an orphan.
            for orphan in self.archive_ids().into_iter().filter(|other| other != id) {
                self.remove_archive(&orphan);
            }
        }
        crate::remote::auth::write_private_json_locked(&index_path, &index, &lock)?;
        Ok(entry)
    }
}

/// The relay's last refusal of this machine's acquire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRefusal {
    pub code: String,
    /// The checkpoint the relay recorded for the lease.
    pub expected_checkpoint: Option<String>,
    pub holder_machine_id: Option<String>,
    pub holder_label: Option<String>,
}

/// Why this machine is not promoted; `code` is stable for status consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionBlock {
    /// `hub_stopped` is set here: the owner stopped the hub, so it never promotes itself.
    HubStopped,
    /// The lease records a checkpoint and this machine has none.
    CheckpointMissing {
        expected: Option<String>,
        /// The machine the lease names, which has that checkpoint.
        holder: Option<String>,
    },
    /// This machine's newest checkpoint is not the one the lease records.
    CheckpointStale {
        have: String,
        expected: Option<String>,
        holder: Option<String>,
    },
    /// The holder's lease is still live (or in grace).
    HolderLive {
        holder: Option<String>,
    },
    Refused {
        code: String,
    },
}

impl PromotionBlock {
    pub fn code(&self) -> &str {
        match self {
            Self::HubStopped => "HUB_STOPPED",
            Self::CheckpointMissing { .. } => "CHECKPOINT_MISSING",
            Self::CheckpointStale { .. } => "CHECKPOINT_STALE",
            Self::HolderLive { .. } => "LEASE_HELD",
            Self::Refused { code } => code.as_str(),
        }
    }
}

impl std::fmt::Display for PromotionBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.describe(f, None)
    }
}

/// The machine that has the bot's recorded state answered and refused this machine's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRefusal {
    pub machine_id: String,
    /// What the owner can do about it.
    pub advice: String,
}

/// A block and, when the state could not be fetched because its machine refused, that refusal.
pub struct ExplainedBlock {
    pub block: PromotionBlock,
    refused: Option<SourceRefusal>,
}

impl std::fmt::Display for ExplainedBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.block.describe(f, self.refused.as_ref())
    }
}

impl PromotionBlock {
    fn describe(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        refused: Option<&SourceRefusal>,
    ) -> std::fmt::Result {
        let none = || "none".to_owned();
        let advice = |holder: &Option<String>, copy| match refused {
            Some(refused) => {
                let holder = holder.as_deref().unwrap_or(&refused.machine_id);
                format!(
                    "The newest state is on {holder}, which does not accept this machine's \
                     pairing as one of the account's: {}",
                    refused.advice
                )
            }
            None => fetch_advice(holder.as_deref(), copy),
        };
        match self {
            Self::HubStopped => {
                f.write_str("the hub is stopped on this machine, so it does not take over")
            }
            Self::CheckpointMissing { expected, holder } => write!(
                f,
                "this machine has no checkpoint; the lease records {}. {}",
                expected.clone().unwrap_or_else(none),
                advice(holder, false)
            ),
            Self::CheckpointStale {
                have,
                expected,
                holder,
            } => write!(
                f,
                "this machine's checkpoint {have} is stale; the lease records {}. {}",
                expected.clone().unwrap_or_else(none),
                advice(holder, true)
            ),
            Self::HolderLive { holder } => {
                write!(
                    f,
                    "{} still holds the supervisor lease",
                    holder.clone().unwrap_or_else(|| "another machine".into())
                )
            }
            Self::Refused { code } => write!(f, "the relay refused the takeover ({code})"),
        }
    }
}

/// What to do when the bot's recorded state could not be fetched from `holder`. Without a `copy`
/// here a forced takeover starts empty.
fn fetch_advice(holder: Option<&str>, copy: bool) -> String {
    let holder = holder.unwrap_or("the machine that ran it last");
    let forced = if copy {
        "continues from this machine's older copy, without the last changes"
    } else {
        "starts the bot empty, because this machine has no copy of it"
    };
    format!(
        "The newest state is on {holder}. If Ferryx is off or not connected there, start Ferryx there \
         and connect it: this machine then takes over by itself, unless {holder} runs the bot \
         again. If it is connected already, run `ferryx-cli supervisor bots host <id>` and then \
         `ferryx-cli supervisor bots unhost` on {holder}, which hands the bot over again. If that \
         machine is gone, `ferryx hub move-here --force --confirm` here {forced}"
    )
}

/// The block reason for the given inputs; `None` when nothing blocks a promotion.
pub fn block_reason_for(
    hub_stopped: bool,
    local: Option<&str>,
    refusal: Option<&LeaseRefusal>,
) -> Option<PromotionBlock> {
    if hub_stopped {
        return Some(PromotionBlock::HubStopped);
    }
    let refusal = refusal?;
    let expected = refusal.expected_checkpoint.clone();
    let holder = refusal
        .holder_label
        .clone()
        .or_else(|| refusal.holder_machine_id.clone());
    Some(match refusal.code.as_str() {
        LEASE_CHECKPOINT_MISMATCH => match local {
            None => PromotionBlock::CheckpointMissing { expected, holder },
            Some(have) => PromotionBlock::CheckpointStale {
                have: have.to_owned(),
                expected,
                holder,
            },
        },
        "LEASE_HELD" => PromotionBlock::HolderLive { holder },
        code => PromotionBlock::Refused {
            code: code.to_owned(),
        },
    })
}

/// What status shows about promotion and replication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromotionStatus {
    pub block_code: Option<String>,
    pub block_reason: Option<String>,
    pub checkpoint_id: Option<String>,
    pub checkpoint_age_secs: Option<u64>,
    /// See [`CheckpointState::takeover_problem`].
    pub takeover_problem: Option<Trouble>,
}

#[derive(Debug, Default)]
struct Inner {
    local: Option<StoredCheckpoint>,
    published: Option<String>,
    reported: Option<String>,
    staged: Option<String>,
    hub_stopped: bool,
    refusal: Option<LeaseRefusal>,
    source_refusal: Option<SourceRefusal>,
    /// The checkpoint of the released (not lapsed) free lease the last query found, unless the
    /// relay says it is not the holder's final one, and the fence a grant of it to this machine
    /// has.
    released: Option<(String, u64)>,
    /// What the hub database here is to the lease, kept in `takeover_file`.
    takeover: Option<Takeover>,
    takeover_file: Option<PathBuf>,
    /// The final release is on its way: a renew answered meanwhile does not mean the bot runs on.
    releasing: bool,
    /// Why this machine holds the lease and runs no hub: the imported database did not open.
    start_failed: Option<Trouble>,
    /// Since when, and why, the hub start is refused because the database is still to be
    /// converted or another hub owns it.
    upgrade_refused: Option<(tokio::time::Instant, String)>,
}

/// What is wrong with the hub this machine holds the lease for, as status and `host` say it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trouble {
    pub code: String,
    pub message: String,
}

/// How long a refused hub start may stay silent before it is a health issue and an app notice.
const UPGRADE_OVERDUE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The hub did not open on the state it took over ([`CheckpointState::note_start_failed`]).
const SUPERVISOR_HUB_NOT_STARTED: &str = "SUPERVISOR_HUB_NOT_STARTED";

impl Inner {
    fn publish(&mut self, entry: StoredCheckpoint) {
        self.staged = Some(entry.id.clone());
        self.published = Some(entry.id.clone());
        self.local = Some(entry);
    }

    fn unfinished(&self) -> Option<Unfinished> {
        let takeover = self.takeover.as_ref()?;
        (takeover.step != Step::Done).then(|| Unfinished {
            newest: takeover.newest(),
        })
    }
}

/// Promotion inputs shared by the lease client, the hub runtime and status.
#[derive(Debug, Default)]
pub struct CheckpointState {
    inner: parking_lot::Mutex<Inner>,
    /// Moves to this machine under way ([`Self::begin_move`]).
    moves: AtomicUsize,
    /// Orders the writes of the takeover record.
    saving: tokio::sync::Mutex<()>,
}

/// The hub database here is not the bot's newest state, so no checkpoint of it may be published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    /// The recorded checkpoint that is, when it is known: a release may name it again.
    pub newest: Option<String>,
}

/// Holds automatic takeovers back until dropped ([`CheckpointState::begin_move`]).
pub struct MoveUnderWay(Arc<CheckpointState>);

impl Drop for MoveUnderWay {
    fn drop(&mut self) {
        self.0.moves.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(not(any(test, feature = "test-support")))]
static SHARED: std::sync::LazyLock<Arc<CheckpointState>> = std::sync::LazyLock::new(Arc::default);
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// One daemon per test thread, so no test takes another's pending import.
    static SHARED: Arc<CheckpointState> = Arc::default();
}

/// This daemon's state.
pub fn shared() -> Arc<CheckpointState> {
    #[cfg(not(any(test, feature = "test-support")))]
    return Arc::clone(&*SHARED);
    #[cfg(any(test, feature = "test-support"))]
    return SHARED.with(Arc::clone);
}

/// [`CheckpointState::status`] of this daemon at `now` (unix seconds).
pub fn promotion_status(now: u64) -> PromotionStatus {
    shared().status(now)
}

impl CheckpointState {
    /// The newest checkpoint stored on this machine.
    pub fn local(&self) -> Option<StoredCheckpoint> {
        self.inner.lock().local.clone()
    }

    pub fn set_local(&self, local: Option<StoredCheckpoint>) {
        self.inner.lock().local = local;
    }

    /// Forgets everything known of the bot hosted before, so the next one never reports or
    /// releases with its checkpoint. The next open records its own `hub_stopped`.
    pub fn reset_for_bot(&self) {
        let mut inner = self.inner.lock();
        *inner = Inner {
            hub_stopped: inner.hub_stopped,
            ..Inner::default()
        };
    }

    /// A person moves the bot here: until the guard drops, only the move itself asks for the
    /// lease. The standby's own takeover would otherwise race the move's import, and run the bot
    /// on this machine's old database when that import is refused.
    pub fn begin_move(self: &Arc<Self>) -> MoveUnderWay {
        self.moves.fetch_add(1, Ordering::SeqCst);
        MoveUnderWay(Arc::clone(self))
    }

    /// Whether this machine leaves the lease alone unless a person asks: the owner stopped the
    /// hub here, or a move is under way.
    pub fn waits_for_a_person(&self) -> bool {
        self.hub_stopped() || self.moves.load(Ordering::SeqCst) > 0
    }

    /// A lapsed holder's last report cannot be continued, for `refused`: the hub goes on, on
    /// purpose, with what this machine had, which is nothing without an `own_copy`.
    pub fn note_import_refused(&self, refused: MoveError, own_copy: bool) {
        let runs = if own_copy {
            "the bot runs here from this machine's own older copy"
        } else {
            "the bot started empty here, because this machine had no copy of it"
        };
        let mut inner = self.inner.lock();
        let fence = inner.takeover.as_ref().map_or(0, |takeover| takeover.fence);
        let older_copy = Some(Trouble {
            code: refused.code,
            message: format!(
                "{runs}, without the last state its previous machine reported: {}. That machine \
                 still has its own hub database; copy it before it takes the bot back if you need it",
                refused.message
            ),
        });
        inner.takeover = Some(Takeover {
            older_copy,
            ..Takeover::done(fence)
        });
    }

    /// Why this machine, which holds the lease, runs no hub, or runs it without the state its
    /// last holder reported. The latter is kept until the next takeover.
    pub fn takeover_problem(&self) -> Option<Trouble> {
        if let Some((trouble, true)) = self.upgrade_refused() {
            return Some(trouble);
        }
        let inner = self.inner.lock();
        inner
            .start_failed
            .clone()
            .or_else(|| inner.takeover.as_ref()?.older_copy.clone())
    }

    /// The hub start is refused until the database can be converted (`why`), or (`None`) it
    /// opened. The time of the first refusal is kept.
    pub fn note_upgrade_refused(&self, why: Option<String>) {
        let mut inner = self.inner.lock();
        let since = inner.upgrade_refused.take().map(|(since, _)| since);
        inner.upgrade_refused =
            why.map(|why| (since.unwrap_or_else(tokio::time::Instant::now), why));
    }

    /// Why the hub start is refused for now, and whether that has lasted long enough to be a
    /// problem.
    pub fn upgrade_refused(&self) -> Option<(Trouble, bool)> {
        let inner = self.inner.lock();
        let (since, why) = inner.upgrade_refused.as_ref()?;
        let trouble = Trouble {
            code: ferryx_hub::storage::HUB_UPGRADE_PENDING.to_owned(),
            message: why.clone(),
        };
        Some((trouble, since.elapsed() >= UPGRADE_OVERDUE))
    }

    /// The hub did not open for the lease this machine holds, or (`None`) it did.
    pub fn note_start_failed(&self, error: Option<String>) {
        self.inner.lock().start_failed = error.map(|error| Trouble {
            code: SUPERVISOR_HUB_NOT_STARTED.to_owned(),
            message: format!(
                "this machine holds the bot but its hub did not open on the state it took over \
                 ({error}). That state is kept: run `ferryx-cli supervisor bots unhost` here, then \
                 host the bot here again or on another machine"
            ),
        });
    }

    /// The hub lost the lease while it ran, so its last checkpoint misses what it wrote since: a
    /// release that gives up a late grant must not record it as the final one.
    pub fn forget_published(&self) {
        self.inner.lock().published = None;
    }

    pub fn hub_stopped(&self) -> bool {
        self.inner.lock().hub_stopped
    }

    /// The owner's `hub_stopped` here: a stopped machine never promotes itself.
    pub fn set_hub_stopped(&self, stopped: bool) {
        let mut inner = self.inner.lock();
        inner.hub_stopped = stopped;
        if let Some(takeover) = inner.takeover.as_mut().filter(|t| t.step == Step::Owed) {
            takeover.runs_here = !stopped;
        }
    }

    /// This machine's hub database now reflects checkpoint `id` (it exported or imported it).
    pub fn set_own(&self, id: &str) {
        let mut inner = self.inner.lock();
        inner.staged = Some(id.to_owned());
        if inner.published.as_deref() == Some(id) {
            return;
        }
        inner.published = None;
    }

    /// The holder exported `entry`: newest local, reported on the next renew.
    pub fn publish(&self, entry: StoredCheckpoint) {
        self.inner.lock().publish(entry);
    }

    /// [`Self::publish`] of an export of the database as it stood at `base`
    /// ([`Self::takeover`]). False, with nothing changed, when that database was not this hold's
    /// own state, or a grant came in while it was exported.
    pub fn publish_from(&self, base: &Option<Takeover>, entry: StoredCheckpoint) -> bool {
        let mut inner = self.inner.lock();
        if inner.unfinished().is_some() || inner.takeover != *base {
            return false;
        }
        inner.publish(entry);
        true
    }

    pub fn takeover(&self) -> Option<Takeover> {
        self.inner.lock().takeover.clone()
    }

    /// Why the hub database here may not be published. `None`: it is this hold's own state.
    pub fn unfinished(&self) -> Option<Unfinished> {
        self.inner.lock().unfinished()
    }

    /// Reads the record of the hosted bot's last takeover from `file`, before its hub runs.
    pub async fn load_takeover(&self, file: Option<PathBuf>) {
        let takeover = match &file {
            Some(path) => takeover::load(path).await,
            None => None,
        };
        let mut inner = self.inner.lock();
        inner.takeover = takeover;
        inner.takeover_file = file;
    }

    /// Writes the record down. Until it is, nothing may act on what it says.
    pub async fn save_takeover(&self) -> Result<(), String> {
        let _saving = self.saving.lock().await;
        self.write_takeover().await
    }

    async fn write_takeover(&self) -> Result<(), String> {
        let (file, takeover) = {
            let inner = self.inner.lock();
            (inner.takeover_file.clone(), inner.takeover.clone())
        };
        match file.zip(takeover) {
            Some((file, takeover)) if takeover.step != Step::Unreadable => {
                takeover::save(file, takeover).await
            }
            _ => Ok(()),
        }
    }

    /// The hub is open on the state `taken` owed: its database is this hold's own from here on. A
    /// grant that arrived meanwhile stays owed. When the record cannot be written the import stays
    /// owed too: a restart would otherwise import the checkpoint again over what the hub wrote.
    pub async fn finish_takeover(&self, taken: Option<Takeover>) -> Result<(), String> {
        let _saving = self.saving.lock().await;
        {
            let mut inner = self.inner.lock();
            if let (Some(takeover), Some(taken)) = (inner.takeover.as_mut(), &taken) {
                if takeover.step == Step::Owed
                    && takeover.fence == taken.fence
                    && takeover.checkpoint_id == taken.checkpoint_id
                {
                    takeover.step = Step::Done;
                }
            }
        }
        let written = self.write_takeover().await;
        if written.is_err() {
            let mut inner = self.inner.lock();
            if let (Some(takeover), Some(taken)) = (inner.takeover.as_mut(), &taken) {
                if takeover.step == Step::Done && taken.step == Step::Owed {
                    *takeover = taken.clone();
                }
            }
        }
        written
    }

    /// Before the lease is asked for: when the last query found the bot handed over and this
    /// machine has its final state, a grant will owe that import. Noted first, because the answer
    /// may be lost with this process. Returns whether there is something to save.
    pub fn note_asking(&self) -> bool {
        let mut inner = self.inner.lock();
        let Some((checkpoint, fence)) = inner.released.clone() else {
            return false;
        };
        let have = inner
            .local
            .as_ref()
            .is_some_and(|local| local.pulled && local.id == checkpoint);
        let own_hold = inner
            .takeover
            .as_ref()
            .is_some_and(|takeover| takeover.fence == fence);
        if !have || own_hold {
            return false;
        }
        inner.takeover = Some(Takeover {
            step: Step::Asked,
            checkpoint_id: Some(checkpoint),
            handoff: true,
            ..Takeover::done(fence)
        });
        true
    }

    /// The hub database here no longer is what the last import staged.
    pub fn forget_own(&self) {
        self.inner.lock().staged = None;
    }

    /// The final release is about to be sent, naming `checkpoint`.
    pub fn release_with(&self, checkpoint: Option<String>) {
        let mut inner = self.inner.lock();
        inner.published = checkpoint;
        inner.releasing = true;
    }

    pub fn releasing(&self) -> bool {
        self.inner.lock().releasing
    }

    /// The hub runs: whatever release was on its way is over.
    pub fn note_running(&self) {
        self.inner.lock().releasing = false;
    }

    /// The published checkpoint the relay has not acknowledged yet (sent with a renew).
    pub fn unreported(&self) -> Option<String> {
        let inner = self.inner.lock();
        inner
            .published
            .clone()
            .filter(|id| inner.reported.as_deref() != Some(id.as_str()))
    }

    /// The newest checkpoint this holder published (sent with its release).
    pub fn published(&self) -> Option<String> {
        self.inner.lock().published.clone()
    }

    pub fn mark_reported(&self, id: &str) {
        self.inner.lock().reported = Some(id.to_owned());
    }

    /// The relay refused this machine's acquire (`None` clears the last refusal).
    pub fn note_refusal(&self, refusal: Option<LeaseRefusal>) {
        self.inner.lock().refusal = refusal;
    }

    /// The last fetch of the recorded state from its holder was refused; `None` when it ended any
    /// other way.
    pub fn note_source_refusal(&self, refused: Option<SourceRefusal>) {
        self.inner.lock().source_refusal = refused;
    }

    /// [`Self::block_reason`] in words that say what is true of the machine with the state.
    pub fn explained_block(&self) -> Option<ExplainedBlock> {
        let block = self.block_reason()?;
        let inner = self.inner.lock();
        let holder = inner
            .refusal
            .as_ref()
            .and_then(|refusal| refusal.holder_machine_id.as_deref());
        let refused = inner
            .source_refusal
            .clone()
            .filter(|refused| holder == Some(refused.machine_id.as_str()));
        Some(ExplainedBlock { block, refused })
    }

    /// A standby's lease query: held stays a refusal, and so does a free lease a running move
    /// reservation keeps for another machine (`LEASE_RESERVED`, naming the move target); a free
    /// lease is promotable when it records no checkpoint or this machine's newest one, or when
    /// its row names this machine (`machine_id`) as holder. The relay grants a row's own holder
    /// whatever checkpoint the row records (`account::supervisor_lease::acquire`), and that holder's own state is at
    /// least as new as anything it reported: a lagging recorded checkpoint (a replica restored
    /// before its newest renew, or renews a standby relay never recorded) must not strand it.
    pub fn note_query(&self, ack: &SupervisorLeaseAck, machine_id: &str) {
        use crate::daemon::supervisor_lease_role::Reservation;
        let mut inner = self.inner.lock();
        let local = inner.local.as_ref().map(|local| local.id.clone());
        inner.released = match (ack.outcome, &ack.released, &ack.checkpoint_id, ack.fence) {
            (SupervisorLeaseOutcome::Released, Some(released), Some(checkpoint), Some(fence))
                if released.records_final_state() != Some(false) =>
            {
                // The relay keeps a holder's fence when it takes its own bot back.
                let own = ack.holder_machine_id.as_deref() == Some(machine_id);
                Some((checkpoint.clone(), if own { fence } else { fence + 1 }))
            }
            _ => None,
        };
        let refusal = match (ack.outcome, Reservation::from_wire(ack)) {
            (SupervisorLeaseOutcome::Refused, _) => refusal_of(ack),
            (
                SupervisorLeaseOutcome::Released,
                Reservation::Live {
                    target,
                    target_label,
                },
            ) if target != machine_id => Some(LeaseRefusal {
                code: LEASE_RESERVED.to_owned(),
                expected_checkpoint: ack.checkpoint_id.clone(),
                holder_machine_id: Some(target),
                holder_label: target_label,
            }),
            (SupervisorLeaseOutcome::Released, _)
                if ack.holder_machine_id.as_deref() == Some(machine_id) =>
            {
                None
            }
            (SupervisorLeaseOutcome::Released, _) => match ack.checkpoint_id.as_deref() {
                Some(expected) if Some(expected) != local.as_deref() => Some(LeaseRefusal {
                    code: LEASE_CHECKPOINT_MISMATCH.to_owned(),
                    expected_checkpoint: Some(expected.to_owned()),
                    holder_machine_id: ack.holder_machine_id.clone(),
                    holder_label: ack.holder_label.clone(),
                }),
                _ => None,
            },
            _ => None,
        };
        inner.refusal = refusal;
    }

    /// Auto-promotion: a standby asks for the lease only when the owner has not stopped the hub
    /// here and the last query found the lease free with a matching (or no) checkpoint.
    pub fn may_auto_acquire(&self) -> bool {
        let inner = self.inner.lock();
        !inner.hub_stopped && inner.refusal.is_none()
    }

    /// The checkpoint a free lease records that this machine lacks, when holding it is all that
    /// keeps this machine from promoting: the owner has not stopped the hub here and the last
    /// refusal is the checkpoint rule's. The lease client pulls it from a machine that has it
    /// (the released holder first) instead of leaving the lease without a holder.
    pub fn recorded_to_sync(&self) -> Option<String> {
        let inner = self.inner.lock();
        if inner.hub_stopped {
            return None;
        }
        inner
            .refusal
            .as_ref()
            .filter(|refusal| refusal.code == LEASE_CHECKPOINT_MISMATCH)
            .and_then(|refusal| refusal.expected_checkpoint.clone())
    }

    /// The relay granted an acquire at `fence` recording `checkpoint`. A takeover (`was_holder`
    /// false) whose recorded checkpoint is this machine's newest pulled one owes its import before
    /// the hub runs or publishes ([`Self::pending_import`]). The caller saves the record
    /// ([`Self::save_takeover`]) before it acts on the grant.
    ///
    /// The import is a hand-off when the last query found the lease released, with that checkpoint
    /// recorded as the holder's final one, at the fence before this grant
    /// ([`crate::remote::protocol::SupervisorLeaseReleased::records_final_state`]): a clean
    /// `hub stop`, an unhost and a move publish it after the hub generation ended
    /// ([`publish_then_release`]). A relay too old to say so is believed, as its plain releases
    /// are clean stops too. Anything else (a lapsed holder's last report, a holder removed from
    /// the account, a row from an older relay epoch, a takeover no query preceded) may be older
    /// than what the holder ran: a restore.
    ///
    /// The relay gives a machine that takes its own bot back the same fence, so a record at the
    /// granted fence is about this very hold: what it owed it still owes, and a finished takeover
    /// is not repeated over what the hub wrote since.
    pub fn note_granted(&self, checkpoint: Option<&str>, was_holder: bool, fence: Option<u64>) {
        use crate::account::supervisor_lease::fence_epoch;
        let mut inner = self.inner.lock();
        inner.refusal = None;
        inner.releasing = false;
        let released = inner.released.take();
        let fence = fence.unwrap_or(0);
        let earlier = inner.takeover.take();
        if was_holder {
            inner.takeover = earlier
                .filter(|takeover| takeover.step != Step::Asked)
                .map(|takeover| Takeover { fence, ..takeover });
            return;
        }
        // Across a relay epoch the fence says nothing. What was owed then is still newer than the
        // copy here.
        let same_hold = earlier.filter(|takeover| {
            takeover.fence == fence
                || takeover.step == Step::Unreadable
                || (takeover.step == Step::Owed
                    && fence_epoch(takeover.fence) != fence_epoch(fence))
        });
        if same_hold.as_ref().is_some_and(|t| t.step == Step::Done) {
            inner.takeover = same_hold;
            return;
        }
        let runs_here = !inner.hub_stopped;
        let pulled = checkpoint.filter(|checkpoint| {
            inner
                .local
                .as_ref()
                .is_some_and(|local| local.id == *checkpoint && local.pulled)
        });
        inner.takeover = Some(match (pulled, same_hold) {
            (Some(checkpoint), same_hold) => {
                let handoff = released
                    .is_some_and(|(released, at)| released == checkpoint && at == fence)
                    || same_hold.is_some_and(|t| {
                        t.handoff && t.checkpoint_id.as_deref() == Some(checkpoint)
                    });
                tracing::info!(
                    checkpoint,
                    handoff,
                    "supervisor promotion takes the recorded checkpoint over"
                );
                Takeover {
                    step: Step::Owed,
                    checkpoint_id: Some(checkpoint.to_owned()),
                    handoff,
                    runs_here,
                    ..Takeover::done(fence)
                }
            }
            (None, Some(owed)) if owed.step != Step::Asked => Takeover { fence, ..owed },
            (None, _) => Takeover::done(fence),
        });
    }

    /// The checkpoint this hold must import before its hub runs, and how.
    pub fn pending_import(&self) -> Option<(String, ImportKind)> {
        let inner = self.inner.lock();
        let owed = inner.takeover.as_ref().filter(|t| t.step == Step::Owed)?;
        let kind = if owed.handoff {
            ImportKind::Handoff
        } else {
            ImportKind::Restore
        };
        Some((owed.checkpoint_id.clone()?, kind))
    }

    /// Whether this machine's hub database already reflects checkpoint `id`.
    pub fn reflects(&self, id: &str) -> bool {
        self.inner.lock().staged.as_deref() == Some(id)
    }

    pub fn block_reason(&self) -> Option<PromotionBlock> {
        let inner = self.inner.lock();
        block_reason_for(
            inner.hub_stopped,
            inner.local.as_ref().map(|local| local.id.as_str()),
            inner.refusal.as_ref(),
        )
    }

    pub fn status(&self, now: u64) -> PromotionStatus {
        let block = self.explained_block();
        let local = self.local();
        PromotionStatus {
            block_code: block.as_ref().map(|block| block.block.code().to_owned()),
            block_reason: block.as_ref().map(ToString::to_string),
            checkpoint_id: local.as_ref().map(|local| local.id.clone()),
            checkpoint_age_secs: local.map(|local| now.saturating_sub(local.at)),
            takeover_problem: self.takeover_problem(),
        }
    }
}

/// The refusal an acquire ack carries, `None` for any other outcome.
pub fn refusal_of(ack: &SupervisorLeaseAck) -> Option<LeaseRefusal> {
    (ack.outcome == SupervisorLeaseOutcome::Refused).then(|| LeaseRefusal {
        code: ack
            .reason_code
            .clone()
            .unwrap_or_else(|| "LEASE_REFUSED".to_owned()),
        expected_checkpoint: ack.checkpoint_id.clone(),
        holder_machine_id: ack.holder_machine_id.clone(),
        holder_label: ack.holder_label.clone(),
    })
}

/// A move refused or failed: the machine error envelope's status, code, message and details.
/// `details` is boxed so the error stays small on every `Result` it rides in.
#[derive(Debug, Clone, PartialEq)]
pub struct MoveError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub details: Box<serde_json::Map<String, serde_json::Value>>,
}

/// The wire code of a move the current holder keeps (its lease is live).
pub const SUPERVISOR_STANDBY: &str = "SUPERVISOR_STANDBY";
/// [`MovePeer`] could not reach the holder over the paired channel.
pub const HOLDER_UNREACHABLE: &str = "HOLDER_UNREACHABLE";

impl MoveError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
            details: Box::default(),
        }
    }

    fn standby(holder_machine_id: Option<String>, holder_label: Option<String>) -> Self {
        let mut error = Self::new(
            409,
            SUPERVISOR_STANDBY,
            "another machine runs the supervisor",
        );
        error.details.insert(
            "holderMachineId".into(),
            serde_json::json!(holder_machine_id),
        );
        error
            .details
            .insert("holderLabel".into(), serde_json::json!(holder_label));
        error
    }

    fn force_required(
        holder_label: Option<String>,
        holder: &str,
        checkpoint_at: Option<u64>,
    ) -> Self {
        let from = holder_label.as_deref().unwrap_or(holder);
        let lost = checkpoint_at.map_or_else(
            || format!("this machine has no copy of the supervisor, so it would start empty and everything on {from} would be lost"),
            |at| format!("changes since {at} on {from} will be lost"),
        );
        let mut error = Self::new(
            409,
            SUPERVISOR_FORCE_REQUIRED,
            format!("{lost}; confirm with force"),
        );
        error
            .details
            .insert("holderLabel".into(), serde_json::json!(holder_label));
        error
            .details
            .insert("checkpointAt".into(), serde_json::json!(checkpoint_at));
        error
    }
}

/// The holder as the move target reaches it: over the paired end-to-end encrypted channel only.
#[async_trait::async_trait]
pub trait MovePeer: Send + Sync {
    /// `POST /api/v1/supervisor/release-to` on `holder`: it stops, publishes a final checkpoint
    /// and releases the lease reserved for `target`. Returns that checkpoint's id;
    /// [`HOLDER_UNREACHABLE`] when the holder cannot be reached.
    async fn release_to(&self, holder: &str, target: &str) -> Result<Option<String>, MoveError>;
    /// `GET /api/v1/supervisor/checkpoint` on `holder`: `(id, archive)` of its newest.
    async fn fetch(&self, holder: &str) -> Result<(String, Vec<u8>), MoveError>;
}

/// This machine's lease client as a move drives it.
#[async_trait::async_trait]
pub trait MoveLease: Send + Sync {
    /// The id the relay knows this machine by (`reserved_for` of a move).
    fn machine_id(&self) -> String;
    /// The relay's view of the lease; `None` when the relay cannot be asked.
    async fn query(&self) -> Option<SupervisorLeaseAck>;
    /// One acquire; true when this machine holds the lease afterwards.
    async fn acquire(&self, force: bool) -> bool;
    /// A failed move gives the lease `previous` released to this machine back to it, recording
    /// `checkpoint` (its final one), so it runs the supervisor again at once. True when the
    /// relay released it reserved for `previous`.
    async fn hand_back(&self, previous: &str, checkpoint: Option<&str>) -> bool;
}

/// Checkpoint import into this machine's hub (todo 7's staged import).
#[async_trait::async_trait]
pub trait MoveImport: Send + Sync {
    /// Checks, without writing, that `archive` (the holder's current checkpoint) would import
    /// as a move's hand-off: a move asks this before the holder releases anything.
    async fn preflight(&self, archive: &Path) -> Result<(), MoveError>;
    /// Stages `archive` for the next hub open. Refusals keep their code
    /// (`SUPERVISOR_IDENTITY_MISMATCH` when this hub has its own different supervisor).
    async fn import(&self, archive: &Path, kind: ImportKind) -> Result<(), MoveError>;
    /// Drops a staged import that will not be used.
    async fn discard(&self);
}

/// The refusal to go back to a lapsed holder's last report, saying what a person can do.
/// `known`: whether the relay tells a hand-over from a lapse at all.
fn lapsed_restore_refused(mut error: MoveError, holder: &str, known: bool) -> MoveError {
    if error.code == ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED {
        let why = if known {
            format!("{holder} went away without handing the bot over")
        } else {
            format!("the account relay is too old to say whether {holder} handed the bot over")
        };
        error.message = format!(
            "{why}: its last report may be older than \
             what it ran, and this bot's conversation cannot go back to an older state ({}). Start \
             Ferryx on {holder} and move the bot again. If that machine is gone, host the bot here \
             (`ferryx-cli supervisor bots host <id>`): it then runs from this machine's own copy, \
             without that report",
            error.message
        );
    }
    error
}

/// Imports checkpoint `id` from the local store unless the hub already reflects it. `granted` is
/// the fence its lease will have here, for the record of the takeover.
async fn import_local(
    importer: &dyn MoveImport,
    store: &CheckpointStore,
    state: &CheckpointState,
    id: &str,
    kind: ImportKind,
    granted: Option<u64>,
) -> Result<bool, MoveError> {
    if let (ImportKind::Handoff, Some(fence)) = (kind, granted) {
        state.inner.lock().released = Some((id.to_owned(), fence));
    }
    if state.reflects(id) {
        return Ok(false);
    }
    importer.import(&store.path_of(id), kind).await?;
    state.set_own(id);
    Ok(true)
}

async fn acquire_or_discard(
    lease: &dyn MoveLease,
    importer: &dyn MoveImport,
    state: &CheckpointState,
    imported: bool,
    force: bool,
) -> Result<bool, MoveError> {
    if lease.acquire(force).await {
        return Ok(true);
    }
    if imported {
        // The old holder may re-acquire its own row; this machine keeps its own database.
        importer.discard().await;
        state.inner.lock().staged = None;
    }
    let refusal = state.inner.lock().refusal.clone();
    Err(match refusal {
        Some(refusal) => MoveError::standby(refusal.holder_machine_id, refusal.holder_label),
        None => MoveError::new(
            503,
            "SUPERVISOR_UNAVAILABLE",
            "the relay did not grant the supervisor lease",
        ),
    })
}

/// Moves the supervisor to this machine. Returns whether it moved (false: already holder).
///
/// Live holder: its current checkpoint is checked first ([`MoveImport::preflight`]), so a
/// checkpoint this machine would refuse leaves the holder running. To check it, that checkpoint
/// is fetched when this machine does not have it yet and saved in the checkpoint store as this
/// machine's newest pulled checkpoint, as a standby pull does ([`holder_checkpoint`]); the check
/// itself writes nothing, and a refused move keeps that saved checkpoint. Then it releases to this
/// machine with a final checkpoint, which is pulled, imported as a hand-off, then acquired
/// (the reservation grants `fence + 1` here). Any failure after the release hands the lease
/// back to the holder ([`MoveLease::hand_back`]) rather than leaving the supervisor on no
/// machine until the reservation lapses. Holder unreachable:
/// only the relay's rule decides (expired + grace + this machine's checkpoint matching the
/// recorded one); otherwise only an explicit `force` takes over. A free lease recording a
/// checkpoint this machine does not have (a retried move after a release-to whose target
/// failed, or a lapsed holder's last report) is first pulled from the machine the row names
/// ([`pull_recorded_from`]); only when that fails is `force` required. A free lease whose release
/// recorded the holder's final checkpoint (a clean `hub stop`, an unhost, or a move, which the
/// relay reports even after its reservation lapsed) is imported as a hand-off: that state was
/// taken after the holder stood its generation down. A lapsed lease stays a restore.
pub async fn move_here(
    lease: &dyn MoveLease,
    peer: &dyn MovePeer,
    importer: &dyn MoveImport,
    store: &CheckpointStore,
    state: &CheckpointState,
    force: bool,
    now: u64,
) -> Result<bool, MoveError> {
    let me = lease.machine_id();
    let Some(ack) = lease.query().await else {
        return Err(MoveError::new(
            503,
            "SUPERVISOR_UNAVAILABLE",
            "the relay cannot be asked for the supervisor lease",
        ));
    };
    let holder = ack.holder_machine_id.clone().unwrap_or_default();
    match ack.outcome {
        SupervisorLeaseOutcome::Granted => Ok(false),
        SupervisorLeaseOutcome::Refused => {
            // A live lease on an unreachable holder: the relay keeps it; force cannot help.
            let unreachable = |error: MoveError| {
                if error.code == HOLDER_UNREACHABLE {
                    MoveError::standby(ack.holder_machine_id.clone(), ack.holder_label.clone())
                } else {
                    error
                }
            };
            let current = holder_checkpoint(
                peer,
                store,
                state,
                &holder,
                ack.checkpoint_id.as_deref(),
                now,
            )
            .await
            .map_err(unreachable)?;
            if let Some(current) = current {
                importer.preflight(&store.path_of(&current)).await?;
            }
            let final_checkpoint = peer.release_to(&holder, &me).await.map_err(unreachable)?;
            match take_released(
                lease,
                peer,
                importer,
                store,
                state,
                &holder,
                final_checkpoint.as_deref(),
                ack.fence.map(|fence| fence + 1),
                now,
            )
            .await
            {
                Ok(moved) => Ok(moved),
                Err(mut error) => {
                    let handed_back = lease.hand_back(&holder, final_checkpoint.as_deref()).await;
                    if handed_back {
                        tracing::warn!(code = %error.code, "supervisor move failed after the release; the lease went back to {holder}");
                    } else {
                        tracing::error!(code = %error.code, "supervisor move failed after the release and the lease could not be handed back to {holder}");
                    }
                    error
                        .details
                        .insert("handedBack".into(), serde_json::json!(handed_back));
                    Err(error)
                }
            }
        }
        _ => {
            let mut local = state.local();
            if let Some(recorded) = ack.checkpoint_id.as_deref() {
                if local.as_ref().is_none_or(|local| local.id != recorded) {
                    if let Some(pulled) = pull_recorded_from(
                        peer,
                        store,
                        std::slice::from_ref(&holder),
                        &me,
                        recorded,
                        now,
                    )
                    .await
                    {
                        state.set_local(Some(pulled.clone()));
                        local = Some(pulled);
                    }
                }
            }
            let matching = match (&ack.checkpoint_id, &local) {
                (None, _) => true,
                (Some(recorded), Some(local)) => *recorded == local.id,
                (Some(_), None) => false,
            };
            if !matching {
                if !force {
                    return Err(MoveError::force_required(
                        ack.holder_label,
                        &holder,
                        local.map(|l| l.at),
                    ));
                }
                // The forced takeover continues from this machine's newest pulled checkpoint
                // (what the confirm said is kept). Its import runs todo 7's identity check, so
                // a hub holding its own different supervisor is refused before the lease moves.
                let mut imported = false;
                if let Some(local) = local.as_ref().filter(|local| local.pulled) {
                    imported =
                        import_local(importer, store, state, &local.id, ImportKind::Restore, None)
                            .await?;
                }
                return acquire_or_discard(lease, importer, state, imported, true).await;
            }
            // A release that recorded its holder's final state is a hand-off. Any other free
            // lease may be a lapsed holder's last report, older than what it ran on: a restore.
            let is_final = ack
                .released
                .as_ref()
                .is_some_and(|released| released.records_final_state() == Some(true));
            let kind = if is_final {
                ImportKind::Handoff
            } else {
                ImportKind::Restore
            };
            let granted = ack
                .fence
                .map(|fence| if holder == me { fence } else { fence + 1 });
            let mut imported = false;
            if let (Some(id), Some(local)) = (&ack.checkpoint_id, &local) {
                if local.pulled {
                    imported = import_local(importer, store, state, id, kind, granted)
                        .await
                        .map_err(|error| {
                            let holder = ack.holder_label.as_deref().unwrap_or(&holder);
                            let known = ack
                                .released
                                .as_ref()
                                .is_none_or(|released| released.records_final_state().is_some());
                            lapsed_restore_refused(error, holder, known)
                        })?;
                }
            }
            acquire_or_discard(lease, importer, state, imported, false).await
        }
    }
}

/// The live holder's current checkpoint, stored here for the move's preflight: the one its
/// lease records when this machine has it already, else its newest fetched now. `None` when
/// the holder has published none yet (its release publishes the first).
async fn holder_checkpoint(
    peer: &dyn MovePeer,
    store: &CheckpointStore,
    state: &CheckpointState,
    holder: &str,
    recorded: Option<&str>,
    now: u64,
) -> Result<Option<String>, MoveError> {
    if let Some(recorded) = recorded {
        let (lookup, wanted) = (store.clone(), recorded.to_owned());
        if ferryx_foundation::task::spawn_blocking(move || lookup.find(&wanted).is_some())
            .await
            .unwrap_or(false)
        {
            return Ok(Some(recorded.to_owned()));
        }
    }
    let (id, bytes) = match peer.fetch(holder).await {
        Ok(fetched) => fetched,
        Err(error) if error.status == 404 => return Ok(None),
        Err(error) => return Err(error),
    };
    let saved = save_blocking(store, &id, bytes, now).await?;
    state.set_local(Some(saved));
    Ok(Some(id))
}

/// After the holder released to this machine: its final checkpoint is pulled (unless stored
/// already), imported as a hand-off and the reserved lease acquired.
#[allow(clippy::too_many_arguments)]
async fn take_released(
    lease: &dyn MoveLease,
    peer: &dyn MovePeer,
    importer: &dyn MoveImport,
    store: &CheckpointStore,
    state: &CheckpointState,
    holder: &str,
    final_checkpoint: Option<&str>,
    granted: Option<u64>,
    now: u64,
) -> Result<bool, MoveError> {
    let mut imported = false;
    if let Some(id) = final_checkpoint {
        let (lookup, wanted) = (store.clone(), id.to_owned());
        if ferryx_foundation::task::spawn_blocking(move || lookup.find(&wanted).is_none())
            .await
            .unwrap_or(true)
        {
            let (served, bytes) = peer.fetch(holder).await?;
            if served != id {
                return Err(MoveError::new(
                    502,
                    "CHECKPOINT_MISMATCH",
                    "the holder served another checkpoint",
                ));
            }
            let saved = save_blocking(store, id, bytes, now).await?;
            state.set_local(Some(saved));
        }
        imported = import_local(importer, store, state, id, ImportKind::Handoff, granted).await?;
    }
    acquire_or_discard(lease, importer, state, imported, false).await
}

/// The checkpoint `recorded` on a free lease, pulled from the first of `sources` (machine ids,
/// the machine the row names first) that serves exactly it, and stored as pulled; this machine
/// and empty ids are skipped. Every archive is checked against its id when stored, so no
/// source can substitute another state. `None`, logged, when no source serves it: a move then
/// needs `force`, and auto-promotion stays blocked (the no-holder alert reports it).
pub async fn pull_recorded_from(
    peer: &dyn MovePeer,
    store: &CheckpointStore,
    sources: &[String],
    me: &str,
    recorded: &str,
    now: u64,
) -> Option<StoredCheckpoint> {
    let mut tried = false;
    for source in sources
        .iter()
        .filter(|source| !source.is_empty() && source.as_str() != me)
    {
        tried = true;
        let (served, bytes) = match peer.fetch(source).await {
            Ok(fetched) => fetched,
            Err(error) => {
                tracing::info!(code = %error.code, "the recorded supervisor checkpoint could not be pulled from {source}");
                continue;
            }
        };
        if served != recorded {
            tracing::info!("{source} serves a newer or other checkpoint than the lease records");
            continue;
        }
        match save_blocking(store, recorded, bytes, now).await {
            Ok(saved) => {
                tracing::info!(checkpoint = %recorded, "pulled the recorded supervisor checkpoint from {source}");
                return Some(saved);
            }
            Err(error) => {
                tracing::warn!(code = %error.code, "the supervisor checkpoint pulled from {source} was not stored");
            }
        }
    }
    if tried {
        tracing::warn!(checkpoint = %recorded, "no machine served the checkpoint the supervisor lease records");
    }
    None
}

/// What a holder's clean `hub stop` did with the supervisor lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanStop {
    /// The final checkpoint was published, then the lease released recording it. `None`: the hub
    /// here had no newer state than the relay records, which stands.
    Released { checkpoint: Option<String> },
    /// No final checkpoint: the lease is kept rather than released with an older checkpoint
    /// recorded (a standby would take over without the last changes).
    NotPublished { error: String },
    /// Published, but the lease client did not release.
    NotReleased { checkpoint: Option<String> },
}

/// A holder's clean stop (plan todo 8): publishes the final checkpoint first, so the release
/// carries it, then releases the lease. The caller checks that this machine holds the lease
/// and has stopped its generation.
pub async fn publish_then_release<P, PF, R, RF>(publish: P, release: R) -> CleanStop
where
    P: FnOnce() -> PF,
    PF: std::future::Future<Output = Result<Option<String>, String>>,
    R: FnOnce() -> RF,
    RF: std::future::Future<Output = bool>,
{
    let checkpoint = match publish().await {
        Ok(checkpoint) => checkpoint,
        Err(error) => {
            tracing::warn!(%error, "hub stop: the final supervisor checkpoint was not published; the lease is kept");
            return CleanStop::NotPublished { error };
        }
    };
    if release().await {
        tracing::info!(
            ?checkpoint,
            "hub stop: supervisor lease released with the final checkpoint"
        );
        CleanStop::Released { checkpoint }
    } else {
        tracing::warn!(
            ?checkpoint,
            "hub stop: the supervisor lease was not released"
        );
        CleanStop::NotReleased { checkpoint }
    }
}

/// [`CheckpointStore::save`] of a pulled checkpoint, on the blocking pool.
pub async fn save_blocking(
    store: &CheckpointStore,
    id: &str,
    bytes: Vec<u8>,
    now: u64,
) -> Result<StoredCheckpoint, MoveError> {
    let (store, id) = (store.clone(), id.to_owned());
    ferryx_foundation::task::spawn_blocking(move || store.save(&id, &bytes, now, true))
        .await
        .map_err(|error| MoveError::new(500, "INTERNAL_ERROR", error.to_string()))?
        .map_err(|error| MoveError::new(502, "CHECKPOINT_INVALID", error.to_string()))
}

#[cfg(test)]
mod upgrade_escalation_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_refused_upgrade_is_a_problem_after_five_minutes_from_the_first_refusal() {
        let state = CheckpointState::default();
        let second = std::time::Duration::from_secs(1);
        state.note_upgrade_refused(Some("another hub".to_owned()));
        tokio::time::advance(std::time::Duration::from_secs(5 * 60) - second).await;
        state.note_upgrade_refused(Some("another hub".to_owned()));
        assert!(!state.upgrade_refused().expect("refused").1);

        tokio::time::advance(second).await;
        assert!(state.upgrade_refused().expect("refused").1);

        state.note_upgrade_refused(None);
        assert!(state.upgrade_refused().is_none());
    }
}
