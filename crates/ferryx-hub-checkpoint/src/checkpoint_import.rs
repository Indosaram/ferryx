//! Import side of the portable supervisor checkpoint (plan todo 7, part B).
//!
//! Import reads an archive written by [`crate::checkpoint::export`] through the same manifest
//! types and archive names, checks the size budget and the target's supervisor identity, maps
//! host ids back to this machine's view, and stages the database as `hub.sqlite.incoming`. The
//! swap into `hub.sqlite` happens only at the next hub open, before any pool is created (see
//! [`open_with_staged_swap`]); the previous file is kept as `hub.sqlite.pre-move-<ts>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_work::store::{apply_in, Context, StoreError};
use ferryx_hub_work::{BlockKind, BlockRef, Command as WorkCommand};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::checkpoint::{
    create_private, create_private_dir, env_key_exported, memory_agent_dir, render_env, sha256_hex,
    visit_archive, CheckpointError, CheckpointManifest, MemorySource, PairedHostMapping,
    PrivateFileWriter, ARCHIVE_DATABASE, ARCHIVE_ENV, ARCHIVE_MANIFEST, ARCHIVE_MEMORY_BUNDLE,
    ARCHIVE_PROFILE, CHECKPOINT_FORMAT_VERSION, CHECKPOINT_MAX_ARCHIVE_BYTES,
    CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES, CHECKPOINT_MAX_COMPRESSED_BYTES,
    CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED, CHECKPOINT_TOO_NEW, HOST_ID_TABLES, LOCAL_HOST_ID,
    MACHINE_HOST_PREFIX, REMOTE_HOST_UNMAPPED, SUPERVISOR_IDENTITY_MISMATCH, UNMAPPED_HOST_PREFIX,
};
use crate::staged_swap::{
    finish_interrupted_swap, suffixed, swap_in, sync_dir_of, BACKUP_SUFFIX, MERGED_SUFFIX,
};

/// The live hub database file name.
const LIVE_DB: &str = "hub.sqlite";
/// Staged database, swapped into `hub.sqlite` at the next hub open.
pub const INCOMING_DB: &str = "hub.sqlite.incoming";
const INCOMING_TMP: &str = "hub.sqlite.incoming.tmp";
/// The copy of the staged database that this machine's own rows are merged into.
const MERGING_DB: &str = "hub.sqlite.merging";
/// Written next to the hub database: what the last import left unmapped.
pub const IMPORT_STATUS_FILE: &str = "checkpoint-import-status.json";
/// A `hub.sqlite.pre-lease-<ts>` file marks an archived (handed-over) hub: it counts as fresh.
const ARCHIVED_PREFIX: &str = "hub.sqlite.pre-lease-";

/// Errors returned by checkpoint import.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// Archive budget, decompression and archive-format failures, with the export side's codes.
    #[error(transparent)]
    Checkpoint(#[from] CheckpointError),
    #[error("SUPERVISOR_IDENTITY_MISMATCH: target holds {target}, checkpoint carries {incoming}")]
    IdentityMismatch { target: String, incoming: String },
    /// The checkpoint's provider did not declare conversation rollback, so restoring its
    /// filesystem would leave the conversation behind. Raised by
    /// [`crate::checkpoint::refuse_unless_manifest_rollback`] before the import writes anything.
    #[error("CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED: {refusal}")]
    ProviderRollbackUnsupported {
        refusal: crate::checkpoint::ProviderRollbackRefusal,
    },
    #[error(
        "CHECKPOINT_TOO_NEW: checkpoint schema_version {incoming} is newer than this build's {supported}"
    )]
    TooNew { incoming: i64, supported: i64 },
    #[error("checkpoint manifest: {0}")]
    Manifest(String),
    #[error("memory restore: {0}")]
    Memory(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Hub(#[from] crate::error::HubError),
    #[error(transparent)]
    Work(#[from] StoreError),
}

impl ImportError {
    /// Stable machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Checkpoint(error) => error.code(),
            Self::IdentityMismatch { .. } => SUPERVISOR_IDENTITY_MISMATCH,
            Self::ProviderRollbackUnsupported { .. } => CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED,
            Self::TooNew { .. } => CHECKPOINT_TOO_NEW,
            Self::Manifest(_) => "CHECKPOINT_MANIFEST_INVALID",
            Self::Memory(_) => "CHECKPOINT_MEMORY_RESTORE_FAILED",
            Self::Io(_) | Self::Sql(_) | Self::Hub(_) | Self::Work(_) => "CHECKPOINT_IMPORT_FAILED",
        }
    }
}

pub use crate::archive::{default_private_writer, write_private_file};

pub struct ImportOptions {
    /// `~/.omo/memory/agents`: the repo lands in `<root>/<agent>-<h8>/repo`
    /// ([`memory_agent_dir`]) for the manifest's `memory_agent`.
    pub memory_root: PathBuf,
    /// Hub env file (`env` in the bot's home) the exported keys are merged into, owner-only.
    pub env_file: PathBuf,
    /// The mhc profile `.omo/omo.jsonc` to restore from the checkpoint; `None` keeps the
    /// target's profile untouched.
    pub profile_omo_jsonc: Option<PathBuf>,
    /// Unix seconds used for `pre-move-<ts>` names and hold timestamps.
    pub now_ts: i64,
    pub write_private: PrivateFileWriter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum MemoryRestore {
    None,
    /// Cloned from the recorded `memory.sync.remote`.
    Remote(String),
    /// Cloned from the travelling git bundle.
    Bundle,
}

/// Result of a staged import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    /// sha256 (hex) of the compressed archive, the export side's `checkpoint_id`.
    pub checkpoint_id: String,
    pub supervisor_id: Option<String>,
    pub staged_db: PathBuf,
    pub unmapped_hosts: Vec<String>,
    pub held_goals: Vec<String>,
    pub memory: MemoryRestore,
    /// Owner-only files written: the merged hub env file when the checkpoint carried keys.
    pub secrets: Vec<PathBuf>,
    pub profile: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostMapping {
    pub unmapped_hosts: Vec<String>,
    pub held_goals: Vec<String>,
    /// Goals an earlier import held that this run released because their host is mapped now.
    pub restored_goals: Vec<String>,
}

/// The local host id for an exported `machine:<id>` host id: `local` for this machine, the
/// paired host id for a paired machine, `None` when that machine is not paired here.
///
/// An `unmapped:<relay>/host/<machine>` host id is a paired computer's relay URL the exporter
/// had no paired-host entry for (its own URL included): the URL names the machine, so it maps
/// like `machine:<machine>`.
pub fn local_host_id(
    host_id: &str,
    own_machine_id: &str,
    paired: &[PairedHostMapping],
) -> Option<String> {
    let machine = match host_id.strip_prefix(MACHINE_HOST_PREFIX) {
        Some(machine) => machine.to_owned(),
        None => relay_host_machine(host_id.strip_prefix(UNMAPPED_HOST_PREFIX)?)?,
    };
    let machine = machine.as_str();
    if machine == own_machine_id {
        return Some(LOCAL_HOST_ID.to_owned());
    }
    paired
        .iter()
        .find(|host| host.machine_id == machine)
        .map(|host| host.host_id.clone())
}

/// The machine id a relay host URL (`https://relay/host/<machine>`, the machine part
/// percent-encoded) names; `None` for anything else.
fn relay_host_machine(host_id: &str) -> Option<String> {
    let (scheme, rest) = host_id.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let (_, encoded) = rest.split_once("/host/")?;
    let encoded = encoded.split(['/', '?', '#']).next()?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut iter = encoded.bytes();
    while let Some(byte) = iter.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let hex = [iter.next()?, iter.next()?];
        bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
    }
    let machine = String::from_utf8(bytes).ok()?;
    (!machine.is_empty()).then_some(machine)
}

fn timestamp(now_ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(now_ts, 0)
        .unwrap_or_default()
        .to_rfc3339()
}

struct Unpacked {
    checkpoint_id: String,
    manifest: CheckpointManifest,
    hub_db: PathBuf,
    memory_bundle: Option<PathBuf>,
    /// Exported env entries; stay in memory until the private writer stores them.
    env: BTreeMap<String, String>,
    profile: Option<Vec<u8>>,
}

/// A single path component: safe to join under a directory.
fn safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

fn invalid(message: impl Into<String>) -> ImportError {
    ImportError::Manifest(message.into())
}

/// Checks the size budget, reads the archive, verifies the manifest and unpacks the database
/// and memory bundle into `staging`. Blocking.
fn unpack(archive: &Path, staging: &Path) -> Result<Unpacked, ImportError> {
    unpack_with_limit(archive, staging, CHECKPOINT_MAX_ARCHIVE_BYTES)
}

/// Streams only the hub database of the checkpoint `archive` to `dest` (owner-only) and
/// returns its manifest. Blocking.
pub fn extract_database(archive: &Path, dest: &Path) -> Result<CheckpointManifest, ImportError> {
    let bytes = fs::metadata(archive)?.len();
    if bytes > CHECKPOINT_MAX_COMPRESSED_BYTES {
        return Err(CheckpointError::TooLarge {
            bytes,
            budget: CHECKPOINT_MAX_COMPRESSED_BYTES,
        }
        .into());
    }
    let compressed = fs::read(archive)?;
    let (mut manifest, mut has_db) = (None, false);
    visit_archive(&compressed, CHECKPOINT_MAX_ARCHIVE_BYTES, |name, entry| {
        match name {
            ARCHIVE_DATABASE => {
                stream_private(entry, dest)?;
                has_db = true;
            }
            ARCHIVE_MANIFEST => manifest = Some(read_buffered(entry)?),
            _ => {}
        }
        Ok(())
    })?;
    let manifest = manifest.ok_or_else(|| invalid(format!("missing {ARCHIVE_MANIFEST}")))?;
    let manifest: CheckpointManifest =
        serde_json::from_slice(&manifest).map_err(|error| invalid(error.to_string()))?;
    validate_manifest(&manifest)?;
    if !has_db {
        return Err(invalid(format!("missing {ARCHIVE_DATABASE}")));
    }
    Ok(manifest)
}

/// Streams `entry` into a new owner-only file at `path`.
fn stream_private(entry: &mut dyn Read, path: &Path) -> Result<(), CheckpointError> {
    let mut file = create_private(path)?;
    io::copy(entry, &mut file)?;
    file.sync_all()?;
    Ok(())
}

/// Reads a small entry (manifest, env, profile) into memory, at most
/// [`CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES`].
fn read_buffered(entry: &mut dyn Read) -> Result<Vec<u8>, CheckpointError> {
    let mut data = Vec::new();
    Read::take(&mut *entry, CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES + 1).read_to_end(&mut data)?;
    let bytes = data.len() as u64;
    if bytes > CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES {
        return Err(CheckpointError::TooLarge {
            bytes,
            budget: CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES,
        });
    }
    Ok(data)
}

/// [`unpack`] with the decompressed bound `limit`: every entry is read through one bounded
/// reader, the database and the memory bundle streamed to owner-only files in `staging`.
fn unpack_with_limit(archive: &Path, staging: &Path, limit: u64) -> Result<Unpacked, ImportError> {
    let bytes = fs::metadata(archive)?.len();
    if bytes > CHECKPOINT_MAX_COMPRESSED_BYTES {
        return Err(CheckpointError::TooLarge {
            bytes,
            budget: CHECKPOINT_MAX_COMPRESSED_BYTES,
        }
        .into());
    }
    let compressed = fs::read(archive)?;
    let checkpoint_id = sha256_hex(&compressed);
    let hub_db = staging.join(ARCHIVE_DATABASE);
    let bundle_path = staging.join("supervisor.bundle");
    let mut manifest: Option<Vec<u8>> = None;
    let mut env_body: Option<Vec<u8>> = None;
    let mut profile: Option<Vec<u8>> = None;
    let (mut has_db, mut has_bundle) = (false, false);
    // Unknown entries (a sessions json in particular) are skipped, still through the bounded
    // reader: sessions start fresh.
    visit_archive(&compressed, limit, |name, entry| {
        match name {
            ARCHIVE_DATABASE => {
                stream_private(entry, &hub_db)?;
                has_db = true;
            }
            ARCHIVE_MEMORY_BUNDLE => {
                stream_private(entry, &bundle_path)?;
                has_bundle = true;
            }
            ARCHIVE_MANIFEST => manifest = Some(read_buffered(entry)?),
            ARCHIVE_ENV => env_body = Some(read_buffered(entry)?),
            ARCHIVE_PROFILE => profile = Some(read_buffered(entry)?),
            _ => {}
        }
        Ok(())
    })?;
    drop(compressed);

    let manifest = manifest.ok_or_else(|| invalid(format!("missing {ARCHIVE_MANIFEST}")))?;
    let manifest: CheckpointManifest =
        serde_json::from_slice(&manifest).map_err(|error| invalid(error.to_string()))?;
    validate_manifest(&manifest)?;

    if !has_db {
        return Err(invalid(format!("missing {ARCHIVE_DATABASE}")));
    }

    let memory_bundle = match &manifest.memory {
        MemorySource::Bundle { .. } if has_bundle => Some(bundle_path),
        MemorySource::Bundle { .. } => {
            return Err(invalid(format!("missing {ARCHIVE_MEMORY_BUNDLE}")))
        }
        MemorySource::Absent | MemorySource::Remote { .. } => None,
    };

    // Only keys the manifest lists and the export allowlist admits: a machine-local key such
    // as FERRYX_HUB_DB never lands in the target env, even from a hand-made archive.
    let env = env_body
        .map(|body| crate::hub_env::parse_env_file(&String::from_utf8_lossy(&body)))
        .unwrap_or_default()
        .into_iter()
        .filter(|(key, _)| manifest.env_keys.contains(key) && env_key_exported(key))
        .collect();

    let profile = if manifest.has_profile {
        Some(profile.ok_or_else(|| invalid(format!("missing {ARCHIVE_PROFILE}")))?)
    } else {
        None
    };
    Ok(Unpacked {
        checkpoint_id,
        manifest,
        hub_db,
        memory_bundle,
        env,
        profile,
    })
}

/// The manifest facts this build must accept before anything is staged: its format version,
/// schema version, a uuid supervisor id and a memory agent name that is a single path component.
fn validate_manifest(manifest: &CheckpointManifest) -> Result<(), ImportError> {
    if !matches!(manifest.format_version, 1 | CHECKPOINT_FORMAT_VERSION) {
        return Err(invalid(format!(
            "unsupported format_version {}",
            manifest.format_version
        )));
    }
    let supported = crate::storage::latest_schema_version();
    if let Some(incoming) = manifest.schema_version {
        if incoming > supported {
            return Err(ImportError::TooNew {
                incoming,
                supported,
            });
        }
    }
    if manifest
        .supervisor_id
        .as_ref()
        .is_some_and(|id| id.len() != 36)
    {
        return Err(invalid("supervisor_id is not a uuid"));
    }
    if !safe_name(&manifest.memory_agent) {
        return Err(invalid(format!(
            "unsafe memory agent {:?}",
            manifest.memory_agent
        )));
    }
    Ok(())
}

/// Refuses unless the target is fresh, archived, or holds the same supervisor.
async fn check_identity(target_hub_dir: &Path, incoming: Option<&str>) -> Result<(), ImportError> {
    let dir = target_hub_dir.to_owned();
    let archived = crate::running_bot::spawn_blocking(move || -> io::Result<bool> {
        match fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries {
                    if entry?
                        .file_name()
                        .to_string_lossy()
                        .starts_with(ARCHIVED_PREFIX)
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(io::Error::other)??;
    let db = target_hub_dir.join(LIVE_DB);
    if archived || !tokio::fs::try_exists(&db).await? {
        return Ok(());
    }
    let pool = crate::storage::connect_readonly(&db).await?;
    let held = async {
        let has_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'supervisor_identity'",
        )
        .fetch_one(&pool)
        .await?;
        if has_table == 0 {
            return Ok::<_, sqlx::Error>(Vec::new());
        }
        sqlx::query_scalar::<_, String>("SELECT supervisor_id FROM supervisor_identity")
            .fetch_all(&pool)
            .await
    }
    .await;
    close_single_connection_pool(&pool).await;
    match held?
        .into_iter()
        .find(|target| Some(target.as_str()) != incoming)
    {
        Some(target) => Err(ImportError::IdentityMismatch {
            target,
            incoming: incoming.unwrap_or("<none>").to_owned(),
        }),
        None => Ok(()),
    }
}

/// Closes a single-connection SQLite pool deterministically so sqlx's worker thread has released
/// the OS file handle before callers rename or delete the file (Windows `Os { code: 32 }`).
async fn close_single_connection_pool(pool: &SqlitePool) {
    use sqlx::Connection as _;
    if pool.size() > 0 {
        if let Ok(conn) = pool.acquire().await {
            let _ = conn.detach().close().await;
        }
    }
    crate::storage::close_fully(pool).await;
}

/// Opens a staged database file as one connection in rollback-journal mode, so the result
/// is a single file that can be renamed without WAL sidecars.
async fn open_staged(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete)
        .busy_timeout(crate::storage::BUSY_TIMEOUT);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
}

/// Maps exported `machine:<id>` host ids to this machine's view, in one transaction.
///
/// `machine:<own>` becomes `local`, a paired machine becomes its paired host id, and any
/// other id stays as it is. An `unmapped:<id>` host (the exporter could not scope it) is
/// unmapped too. Every open goal tied to an unmapped host (through its execution binding or
/// its lane) gets an `owner_decision` block `REMOTE_HOST_UNMAPPED`; it is never redirected to
/// another pane. Run again (a later import, or after pairing), it maps hosts that became
/// paired and closes the block of every goal whose hosts are all mapped now.
pub async fn map_host_ids(
    pool: &SqlitePool,
    own_machine_id: &str,
    paired: &[PairedHostMapping],
    now_ts: i64,
) -> Result<HostMapping, ImportError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Export rewrites `host_id` only in tables that have the column; so does import.
    let mut tables = Vec::new();
    for &table in HOST_ID_TABLES {
        let columns: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pragma_table_info(?) WHERE name = 'host_id'")
                .bind(table)
                .fetch_one(&mut *tx)
                .await?;
        if columns > 0 {
            tables.push(table);
        }
    }
    let mut hosts = BTreeSet::new();
    for &table in &tables {
        let rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT DISTINCT host_id FROM {table}
             WHERE substr(host_id, 1, ?) = ? OR substr(host_id, 1, ?) = ?"
        ))
        .bind(MACHINE_HOST_PREFIX.len() as i64)
        .bind(MACHINE_HOST_PREFIX)
        .bind(UNMAPPED_HOST_PREFIX.len() as i64)
        .bind(UNMAPPED_HOST_PREFIX)
        .fetch_all(&mut *tx)
        .await?;
        hosts.extend(rows);
    }
    let mut mapping = HostMapping::default();
    let mut blocked = BTreeSet::new();
    for host in hosts {
        if let Some(local) = local_host_id(&host, own_machine_id, paired) {
            for &table in &tables {
                // The fleet cache is keyed by host: a stale local row yields to the import.
                let verb = if table == "fleet_inventory_cache" {
                    "UPDATE OR REPLACE"
                } else {
                    "UPDATE"
                };
                sqlx::query(&format!("{verb} {table} SET host_id = ? WHERE host_id = ?"))
                    .bind(&local)
                    .bind(&host)
                    .execute(&mut *tx)
                    .await?;
            }
            continue;
        }
        let goals: Vec<String> = sqlx::query_scalar(
            "SELECT goal_id FROM supervisor_goals
             WHERE phase NOT IN ('done','cancelled')
               AND (goal_id IN (SELECT goal_id FROM supervisor_execution_bindings WHERE host_id = ?)
                    OR lane_key IN (SELECT key FROM lanes WHERE host_id = ?))",
        )
        .bind(&host)
        .bind(&host)
        .fetch_all(&mut *tx)
        .await?;
        blocked.extend(goals);
        mapping.unmapped_hosts.push(host);
    }
    // Neither command types anything, so the fence is never used.
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: now_ts.saturating_mul(1000),
        delivery: None,
    };
    let held: BTreeSet<String> = sqlx::query_scalar(
        "SELECT goal_id FROM work_blocks WHERE kind = 'owner_decision' AND ref = ?
           AND closed_at_ms IS NULL",
    )
    .bind(REMOTE_HOST_UNMAPPED)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let block = || (BlockKind::OwnerDecision, Some(BlockRef::RemoteHostUnmapped));
    for goal_id in &blocked {
        let (kind, reference) = block();
        let open = WorkCommand::OpenBlock {
            kind,
            reference,
            detail: None,
        };
        apply_in(&mut tx, &context, goal_id, open).await?;
        if !held.contains(goal_id) {
            ferryx_hub_work::store::drop_unsent_upgrade_notice(&mut tx, goal_id).await?;
        }
    }
    for goal_id in held.difference(&blocked) {
        let (kind, reference) = block();
        let close = WorkCommand::CloseBlock { kind, reference };
        apply_in(&mut tx, &context, goal_id, close).await?;
        mapping.restored_goals.push(goal_id.clone());
    }
    mapping.held_goals = blocked.into_iter().collect();
    tx.commit().await?;
    Ok(mapping)
}

fn run_git(command: &mut Command) -> Result<(), ImportError> {
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| ImportError::Memory(format!("git: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(ImportError::Memory(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// What import changed outside the staged database, so a failure can put it back.
#[derive(Default)]
struct Undo {
    memory_repo: Option<PathBuf>,
    memory_aside: Option<PathBuf>,
    /// (installed path, previous file moved aside)
    files: Vec<(PathBuf, Option<PathBuf>)>,
    staged_tmp: Option<PathBuf>,
}

impl Undo {
    fn rollback(self) {
        if let Some(tmp) = self.staged_tmp {
            let _ = fs::remove_file(tmp);
        }
        for (installed, aside) in self.files.into_iter().rev() {
            let _ = fs::remove_file(&installed);
            if let Some(aside) = aside {
                if let Err(error) = fs::rename(&aside, &installed) {
                    let path = installed.display();
                    tracing::warn!(%error, %path, "checkpoint rollback: file not restored");
                }
            }
        }
        if let Some(repo) = self.memory_repo {
            let _ = fs::remove_dir_all(&repo);
            if let Some(aside) = self.memory_aside {
                if let Err(error) = fs::rename(&aside, &repo) {
                    let path = repo.display();
                    tracing::warn!(%error, %path, "checkpoint rollback: memory repo not restored");
                }
            }
        }
    }
}

/// Clones the memory repo from the recorded remote or the travelling bundle into
/// `<memory_root>/<agent>-<h8>/repo`. An existing repo is moved aside to `repo.pre-move-<ts>`,
/// never merged.
fn restore_memory(
    manifest: &CheckpointManifest,
    bundle: Option<&Path>,
    memory_root: &Path,
    now_ts: i64,
    undo: &mut Undo,
) -> Result<MemoryRestore, ImportError> {
    let (source, restore) = match (&manifest.memory, bundle) {
        (MemorySource::Remote { remote }, _) => {
            (PathBuf::from(remote), MemoryRestore::Remote(remote.clone()))
        }
        (MemorySource::Bundle { .. }, Some(bundle)) => (bundle.to_owned(), MemoryRestore::Bundle),
        (MemorySource::Bundle { .. }, None) => {
            return Err(invalid(format!("missing {ARCHIVE_MEMORY_BUNDLE}")))
        }
        (MemorySource::Absent, _) => return Ok(MemoryRestore::None),
    };
    let agent_dir = memory_agent_dir(memory_root, &manifest.memory_agent);
    let repo = agent_dir.join("repo");
    fs::create_dir_all(&agent_dir)?;
    if repo.exists() {
        let aside = suffixed(&repo, &format!(".pre-move-{now_ts}"));
        fs::rename(&repo, &aside)?;
        undo.memory_aside = Some(aside);
    }
    undo.memory_repo = Some(repo.clone());
    run_git(
        Command::new("git")
            .arg("clone")
            .arg("--quiet")
            .arg(&source)
            .arg(&repo),
    )?;
    let agent_id = agent_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| manifest.memory_agent.clone());
    let email = format!("{agent_id}@omo.local");
    let config = [
        ("omo.agentid", agent_id.as_str()),
        ("user.name", "OmO Agent"),
        ("user.email", email.as_str()),
        ("commit.gpgsign", "false"),
        ("gc.auto", "0"),
    ];
    for (key, value) in config {
        run_git(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "--local", key, value]),
        )?;
    }
    Ok(restore)
}

/// Installs `body` at `dest` owner-only through `write_private`: written as
/// `<dest>.incoming`, the previous file kept as `<dest>.pre-move-<ts>`, then renamed into place.
fn install_private(
    dest: &Path,
    body: &[u8],
    write_private: &PrivateFileWriter,
    now_ts: i64,
    undo: &mut Undo,
) -> Result<(), ImportError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let incoming = suffixed(dest, ".incoming");
    let _ = fs::remove_file(&incoming);
    (**write_private)(&incoming, body)?;
    let aside = if dest.exists() {
        let aside = suffixed(dest, &format!(".pre-move-{now_ts}"));
        fs::rename(dest, &aside)?;
        Some(aside)
    } else {
        None
    };
    undo.files.push((dest.to_owned(), aside));
    fs::rename(&incoming, dest)?;
    if let Err(error) = ferryx_hub_core::staged_swap::prune_pre_move_backups(
        dest,
        ferryx_hub_core::staged_swap::PRE_MOVE_BACKUPS_KEPT,
    ) {
        tracing::warn!(%error, path = %dest.display(), "old pre-move backup cleanup failed");
    }
    Ok(())
}

/// Merges the exported env entries over the target env file (machine-local keys there stay)
/// and installs the result owner-only. Nothing is written when the checkpoint has no keys.
fn install_env(
    env: &BTreeMap<String, String>,
    env_file: &Path,
    write_private: &PrivateFileWriter,
    now_ts: i64,
    undo: &mut Undo,
) -> Result<Vec<PathBuf>, ImportError> {
    if env.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(parent) = env_file.parent() {
        fs::create_dir_all(parent)?;
    }
    // A setting saved meanwhile waits for the replacement instead of being lost.
    let _lock = crate::hub_env::lock_writes(env_file)?;
    let mut merged = match fs::read_to_string(env_file) {
        Ok(text) => crate::hub_env::parse_env_file(&text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.into()),
    };
    for (key, value) in env {
        // The imported value replaces a local `<KEY>_FILE` pointer to the same secret.
        merged.remove(&format!("{key}_FILE"));
        merged.insert(key.clone(), value.clone());
    }
    install_private(
        env_file,
        render_env(&merged).as_bytes(),
        write_private,
        now_ts,
        undo,
    )?;
    Ok(vec![env_file.to_owned()])
}

#[derive(Serialize)]
struct ImportStatus<'a> {
    checkpoint_id: &'a str,
    supervisor_id: Option<&'a str>,
    source_machine_id: &'a str,
    imported_at: String,
    unmapped_hosts: &'a [String],
    held_goals: &'a [String],
    memory: &'a MemoryRestore,
}

/// What an imported checkpoint continues, which decides whether the provider gate applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// A move's hand-off: the holder's final checkpoint, published after its hub generation
    /// stood down and recorded by the release that reserved the lease for this machine. It is
    /// the supervisor's newest state, so nothing is rewound. The archive never carries a
    /// provider conversation either (sessions start fresh, see [`unpack_with_limit`]), so there
    /// is no conversation a rollback could put back in step: the provider gate does not apply.
    Handoff,
    /// Any other checkpoint (a forced takeover, an auto-promotion, a lapsed holder's last
    /// report): it may be older than the state the supervisor last ran on, so it is a restore
    /// and must pass the provider gate.
    Restore,
}

/// The archive's manifest, read on the blocking pool; `None` when it has none or it does not
/// parse.
async fn peek(archive: &Path) -> Result<Option<CheckpointManifest>, ImportError> {
    let archive = archive.to_owned();
    Ok(
        crate::running_bot::spawn_blocking(move || crate::checkpoint::peek_manifest(&archive))
            .await
            .map_err(io::Error::other)??,
    )
}

fn provider_gate(manifest: &CheckpointManifest) -> Result<(), ImportError> {
    crate::checkpoint::refuse_unless_manifest_rollback(manifest)
        .map_err(|refusal| ImportError::ProviderRollbackUnsupported { refusal })
}

/// Everything [`import_kind`] would refuse before it writes, checked without writing: the
/// manifest this build must accept, the provider gate for a [`ImportKind::Restore`], and the
/// target's supervisor identity. A move runs this on the holder's current checkpoint before
/// it asks the holder to release, so a refusal leaves the holder running.
pub async fn preflight(
    archive: &Path,
    target_hub_dir: &Path,
    kind: ImportKind,
) -> Result<(), ImportError> {
    let manifest = peek(archive)
        .await?
        .ok_or_else(|| invalid(format!("missing or unreadable {ARCHIVE_MANIFEST}")))?;
    validate_manifest(&manifest)?;
    if kind == ImportKind::Restore {
        provider_gate(&manifest)?;
    }
    check_identity(target_hub_dir, manifest.supervisor_id.as_deref()).await
}

/// Import a checkpoint archive written by [`crate::checkpoint::export`] into `target_hub_dir`,
/// staging the database: [`import_kind`] as an [`ImportKind::Restore`].
pub async fn import(
    archive: &Path,
    target_hub_dir: &Path,
    own_machine_id: &str,
    paired: &[PairedHostMapping],
    options: ImportOptions,
) -> Result<ImportOutcome, ImportError> {
    import_kind(
        archive,
        target_hub_dir,
        own_machine_id,
        paired,
        options,
        ImportKind::Restore,
    )
    .await
}

/// Import a checkpoint archive written by [`crate::checkpoint::export`] into `target_hub_dir`,
/// staging the database.
///
/// `paired` lists every machine paired with this one (its local host id and machine id).
/// Nothing is live until the next hub open ([`open_with_staged_swap`]); any failure here
/// rolls back the memory repo, the env file, the profile and the staged file.
///
/// For a [`ImportKind::Restore`] the provider gate runs first, before the staging directory
/// even has a name: a checkpoint whose provider cannot rewind its conversation is refused with
/// [`CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED`] and the target tree is left byte-identical.
pub async fn import_kind(
    archive: &Path,
    target_hub_dir: &Path,
    own_machine_id: &str,
    paired: &[PairedHostMapping],
    options: ImportOptions,
    kind: ImportKind,
) -> Result<ImportOutcome, ImportError> {
    // Gate first: it only reads the archive's manifest, and it must run before the staging
    // directory is created below, so a refusal writes nothing at all.
    if let Some(manifest) = peek(archive).await? {
        validate_manifest(&manifest)?;
        if kind == ImportKind::Restore {
            provider_gate(&manifest)?;
        }
    }
    let staging = target_hub_dir.join(format!(".checkpoint-staging-{}", uuid::Uuid::new_v4()));
    let result = import_staged(
        archive,
        target_hub_dir,
        own_machine_id,
        paired,
        options,
        &staging,
    )
    .await;
    let cleanup = staging.clone();
    let _ = crate::running_bot::spawn_blocking(move || fs::remove_dir_all(cleanup)).await;
    result
}

async fn import_staged(
    archive: &Path,
    target_hub_dir: &Path,
    own_machine_id: &str,
    paired: &[PairedHostMapping],
    options: ImportOptions,
    staging: &Path,
) -> Result<ImportOutcome, ImportError> {
    let unpacked = {
        let (archive, staging) = (archive.to_owned(), staging.to_owned());
        crate::running_bot::spawn_blocking(move || -> Result<Unpacked, ImportError> {
            create_private_dir(&staging)?;
            unpack(&archive, &staging)
        })
        .await
        .map_err(io::Error::other)??
    };
    check_identity(target_hub_dir, unpacked.manifest.supervisor_id.as_deref()).await?;
    let ImportOptions {
        memory_root,
        env_file,
        profile_omo_jsonc,
        now_ts,
        write_private,
    } = options;

    let tmp = target_hub_dir.join(INCOMING_TMP);
    let staged = stage_database(
        &unpacked.hub_db,
        &tmp,
        own_machine_id,
        &unpacked.manifest.source_machine_id,
        paired,
        now_ts,
    )
    .await;
    let mapping = match staged {
        Ok(mapping) => mapping,
        Err(error) => {
            let tmp = tmp.clone();
            let _ = crate::running_bot::spawn_blocking(move || fs::remove_file(tmp)).await;
            return Err(error);
        }
    };

    let manifest = unpacked.manifest.clone();
    let bundle = unpacked.memory_bundle.clone();
    let env = unpacked.env.clone();
    let profile = unpacked.profile.clone();
    let target = target_hub_dir.to_owned();
    let (memory, secrets, profile) = crate::running_bot::spawn_blocking(move || {
        let mut undo = Undo {
            staged_tmp: Some(tmp.clone()),
            ..Undo::default()
        };
        let restored = restore_memory(
            &manifest,
            bundle.as_deref(),
            &memory_root,
            now_ts,
            &mut undo,
        )
        .and_then(|memory| {
            let secrets = install_env(&env, &env_file, &write_private, now_ts, &mut undo)?;
            let profile = match (profile, profile_omo_jsonc) {
                (Some(body), Some(dest)) => {
                    install_private(&dest, &body, &write_private, now_ts, &mut undo)?;
                    Some(dest)
                }
                _ => None,
            };
            // Commit point: the staged file becomes visible to the next open.
            fs::rename(&tmp, target.join(INCOMING_DB))?;
            Ok((memory, secrets, profile))
        });
        if restored.is_err() {
            undo.rollback();
        }
        restored
    })
    .await
    .map_err(io::Error::other)??;

    let source_machine_id = unpacked.manifest.source_machine_id.clone();
    let outcome = ImportOutcome {
        checkpoint_id: unpacked.checkpoint_id,
        supervisor_id: unpacked.manifest.supervisor_id,
        staged_db: target_hub_dir.join(INCOMING_DB),
        unmapped_hosts: mapping.unmapped_hosts,
        held_goals: mapping.held_goals,
        memory,
        secrets,
        profile,
    };
    let status = ImportStatus {
        checkpoint_id: &outcome.checkpoint_id,
        supervisor_id: outcome.supervisor_id.as_deref(),
        source_machine_id: &source_machine_id,
        imported_at: timestamp(now_ts),
        unmapped_hosts: &outcome.unmapped_hosts,
        held_goals: &outcome.held_goals,
        memory: &outcome.memory,
    };
    let body = serde_json::to_vec_pretty(&status).map_err(io::Error::other)?;
    tokio::fs::write(target_hub_dir.join(IMPORT_STATUS_FILE), body).await?;
    Ok(outcome)
}

/// Removes the working copy `merging` with everything SQLite and its open lock left beside it.
fn clear_merging(merging: &Path) -> io::Result<()> {
    let copies = [
        crate::storage::PANE_SESSIONS_BACKUP_SUFFIX,
        crate::storage::WORK_CORE_BACKUP_SUFFIX,
    ];
    for suffix in ["", "-wal", "-shm", "-journal", ".open-lock"]
        .into_iter()
        .chain(copies)
    {
        match fs::remove_file(suffixed(merging, suffix)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Drops machine-local pane session fields (`conversation`, `guard`, `launch_request`, `cwd`)
/// when a checkpoint moves to another computer: the source machine's provider session files,
/// daemon guards, and home/channel paths do not exist here. `pane` is kept so `resume_role_panes`
/// replaces each previously live pane with a fresh seeded conversation on promotion.
async fn clear_source_pane_sessions(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'supervisor_pane_sessions'",
    )
    .fetch_one(pool)
    .await?;
    if exists == 0 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE supervisor_pane_sessions
            SET conversation = NULL,
                guard = NULL,
                launch_request = NULL,
                cwd = ''",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Copies the unpacked database to `tmp`, converts the copy to this build's schema and maps its
/// host ids there. The checkpoint's source
/// machine is recorded in it ([`crate::cron_pin::IMPORT_SOURCE_KEY`]) and a job the exporter
/// left unpinned (a build from before pinning) is pinned to that machine, the one that ran it.
async fn stage_database(
    unpacked_db: &Path,
    tmp: &Path,
    own_machine_id: &str,
    source_machine_id: &str,
    paired: &[PairedHostMapping],
    now_ts: i64,
) -> Result<HostMapping, ImportError> {
    let (from, to) = (unpacked_db.to_owned(), tmp.to_owned());
    crate::running_bot::spawn_blocking(move || -> io::Result<()> {
        // A run that was cut off may have left a journal: SQLite would replay it into the copy.
        for suffix in ["", "-journal", "-wal", "-shm"] {
            match fs::remove_file(suffixed(&to, suffix)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        // Owner-only like every staging copy: the database carries the hub's whole state.
        let mut file = create_private(&to)?;
        io::copy(&mut fs::File::open(&from)?, &mut file)?;
        file.sync_all()
    })
    .await
    .map_err(io::Error::other)??;
    let pool = open_staged(tmp).await?;
    if let Err(error) = crate::storage::migrate(&pool).await {
        close_single_connection_pool(&pool).await;
        return Err(error.into());
    }
    let mapped = map_host_ids(&pool, own_machine_id, paired, now_ts).await;
    // An exporter that did not name itself leaves its rows to no known machine.
    let source = match source_machine_id.trim() {
        "" => crate::cron_pin::UNKNOWN_MACHINE,
        source => source,
    };
    let pane_reset = if source != own_machine_id {
        clear_source_pane_sessions(&pool).await
    } else {
        Ok(())
    };
    let pinned = match pool.acquire().await {
        Ok(mut conn) => match crate::cron_pin::record_import_source(&mut conn, source).await {
            Ok(()) => crate::cron_pin::adopt_unpinned(&mut conn, source).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    // The promotion seals this staged file next; no connection may keep it open.
    close_single_connection_pool(&pool).await;
    pane_reset?;
    pinned?;
    mapped
}

/// Runs blocking file work of the staged swap off the runtime.
async fn swap_files<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> crate::error::Result<T> {
    let done = crate::running_bot::spawn_blocking(work)
        .await
        .map_err(|error| crate::error::HubError::message(format!("staged swap: {error}")))?;
    Ok(done?)
}

/// Copies the staged `incoming` to `merging`, migrates the copy, puts this machine's own rows of
/// `live` into it ([`crate::cron_pin::settle_opened`]) and seals it.
async fn merge_staged(
    incoming: &Path,
    live: &Path,
    merging: &Path,
    pinning: &crate::cron_pin::Pinning,
) -> crate::error::Result<()> {
    let (from, to) = (incoming.to_owned(), merging.to_owned());
    swap_files(move || {
        clear_merging(&to)?;
        // Owner-only like every staging copy: the database carries the hub's whole state.
        io::copy(&mut fs::File::open(&from)?, &mut create_private(&to)?)
    })
    .await?;
    let previous = tokio::fs::try_exists(live).await?.then_some(live);
    let pool = crate::storage::connect_for_hub(merging).await?;
    let mut settled = crate::cron_pin::settle_opened(&pool, previous, pinning).await;
    if let (Ok(()), Some(previous)) = (&settled, previous.and_then(|path| path.to_str())) {
        settled = ferryx_hub_work::store::keep_accepted_notices(&pool, previous)
            .await
            .map_err(Into::into);
    }
    crate::storage::close_fully(&pool).await;
    settled?;
    crate::storage::seal(merging).await
}

/// Swaps a staged `hub.sqlite.incoming` into place of `live`, with this machine's own rows merged
/// into it first. The live database and the staged file stay as they are until the merged copy is
/// complete and on disk, so an end at any step leaves the old database or the merged one under the
/// live name ([`finish_interrupted_swap`]), and the next open starts from the same staged file
/// again; merging a second time changes nothing. All of it runs under the `hub.sqlite.open-lock`
/// that [`crate::storage::connect`] takes, so no other opener comes between. `reach` is asked after
/// each step, so a test can end there.
async fn swap_staged(
    live: &Path,
    now_ts: i64,
    pinning: &crate::cron_pin::Pinning,
    reach: &(dyn Fn(&str) -> io::Result<()> + Sync),
) -> crate::error::Result<()> {
    let incoming = live.with_file_name(INCOMING_DB);
    if !tokio::fs::try_exists(&incoming).await? {
        return Ok(());
    }
    let locked = live.to_owned();
    let _open_lock = swap_files(move || {
        let lock = crate::storage::lock_open(&locked)?;
        finish_interrupted_swap(&locked)?;
        Ok(lock)
    })
    .await?;
    // Checked again under the lock: another opener may have swapped it in meanwhile.
    if !tokio::fs::try_exists(&incoming).await? {
        return Ok(());
    }
    reach("staged")?;
    let merging = live.with_file_name(MERGING_DB);
    if let Err(error) = merge_staged(&incoming, live, &merging, pinning).await {
        if let Err(error) = swap_files(move || clear_merging(&merging)).await {
            tracing::warn!(%error, "an unfinished merge of a staged hub database was not removed");
        }
        return Err(error);
    }
    let to = live.to_owned();
    let (merged, stamp) = swap_files(move || {
        // A swap repeated within the same second keeps the first backup.
        let stamp = (now_ts..)
            .find(|stamp| !suffixed(&to, &format!("{BACKUP_SUFFIX}{stamp}")).exists())
            .unwrap_or(now_ts)
            .to_string();
        let merged = suffixed(&to, &format!("{MERGED_SUFFIX}{stamp}"));
        fs::rename(&merging, &merged)?;
        clear_merging(&merging)?;
        sync_dir_of(&merged)?;
        Ok((merged, stamp))
    })
    .await?;
    reach("merged")?;
    let to = live.to_owned();
    swap_files(move || {
        swap_in(&to, &merged, &stamp, &|from: &Path, to: &Path| {
            fs::rename(from, to)
        })
    })
    .await?;
    reach("swapped")?;
    swap_files(move || {
        fs::remove_file(&incoming)?;
        sync_dir_of(&incoming)
    })
    .await
}

/// Hub open with the staged swap: applies a pending `hub.sqlite.incoming` next to `db_path`
/// ([`swap_staged`]), then opens and converts the database, which this process owns from here on
/// ([`crate::storage::own`]). The swap runs before the pool exists,
/// so no connection of this process holds the old file (Windows refuses to rename an open file).
/// Only the daemon's [`crate::hub::Hub::open`] calls this; a process opening beside the daemon
/// (`ferryx-cli mcp`) uses [`crate::storage::connect`] and leaves the staged file for the daemon.
///
/// This machine's run state, its own jobs the holder does not know yet, its deletions and a newer
/// stop or resume come along from the replaced database, so the import never replays, rewinds or
/// revives them.
pub async fn open_with_staged_swap(
    db_path: &Path,
    now_ts: i64,
) -> crate::error::Result<SqlitePool> {
    let owned = db_path.to_owned();
    crate::running_bot::spawn_blocking(move || crate::storage::own(&owned))
        .await
        .map_err(|error| {
            crate::error::HubError::message(format!("hub database owner: {error}"))
        })??;
    swap_staged(db_path, now_ts, &crate::cron_pin::current(), &|_: &str| {
        Ok(())
    })
    .await?;
    crate::storage::connect_for_hub(db_path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{
        build_archive, export, read_archive, ExportRequest,
        CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED, CHECKPOINT_TOO_LARGE, SUPERVISOR_MEMORY_AGENT,
    };
    use ferryx_hub_work::store::apply;

    const SUP: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const OTHER_SUP: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const PROJECT: &str = "cccccccc-0000-4000-8000-000000000003";
    const G1: &str = "dddddddd-0000-4000-8000-000000000001";
    const G2: &str = "dddddddd-0000-4000-8000-000000000002";
    const G3: &str = "dddddddd-0000-4000-8000-000000000003";
    const NOW: &str = "2026-11-01T00:00:00Z";
    const SEEN: [&str; 3] = [
        "1700000000.000100",
        "1700000000.000200",
        "1700000000.000300",
    ];

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ferryx-checkpoint-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn git_ok(args: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A memory repo with one commit; returns its HEAD.
    fn memory_source(dir: &Path) -> String {
        fs::create_dir_all(dir).unwrap();
        let repo = dir.to_str().unwrap();
        git_ok(&["init", "-q", repo]);
        fs::write(dir.join("facts.md"), "owner prefers small diffs\n").unwrap();
        git_ok(&["-C", repo, "add", "."]);
        git_ok(&[
            "-C",
            repo,
            "commit",
            "-q",
            "-m",
            "chore(facts): extract 1 fact",
        ]);
        git_ok(&["-C", repo, "rev-parse", "HEAD"])
    }

    async fn exec(pool: &SqlitePool, sql: &str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        query.execute(pool).await.unwrap();
    }

    async fn seed_identity(pool: &SqlitePool, supervisor_id: &str) {
        exec(
            pool,
            "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES(?, 'owner:u1', ?)",
            &[supervisor_id, NOW],
        )
        .await;
    }

    fn paired(host_id: &str, machine_id: &str) -> PairedHostMapping {
        PairedHostMapping {
            host_id: host_id.to_owned(),
            machine_id: machine_id.to_owned(),
        }
    }

    #[test]
    fn an_unmapped_relay_url_maps_by_the_machine_it_names() {
        let paired = [paired("https://relay.example/host/machine-c", "machine-c")];
        // The exporter had no paired-host entry for this machine's own URL: it is local here.
        assert_eq!(
            local_host_id(
                "unmapped:https://relay.example/host/machine-a",
                "machine-a",
                &paired
            ),
            Some(LOCAL_HOST_ID.to_owned())
        );
        assert_eq!(
            local_host_id(
                "unmapped:https://relay.example/host/machine%2Dc",
                "machine-a",
                &paired
            ),
            Some("https://relay.example/host/machine-c".to_owned())
        );
        // A machine not paired here, or a key that names no machine, stays unmapped.
        assert_eq!(
            local_host_id(
                "unmapped:https://relay.example/host/machine-d",
                "machine-a",
                &paired
            ),
            None
        );
        assert_eq!(
            local_host_id("unmapped:stranger", "machine-a", &paired),
            None
        );
        assert_eq!(
            local_host_id("unmapped:https://relay.example/host/", "machine-a", &paired),
            None
        );
    }

    /// The hub of machine-a. Host ids are as machine-a sees them: `local`, or its paired host
    /// ids `mac-b` (machine-b) and `mac-c` (machine-c).
    async fn source_hub(dir: &Path, goals: &[(&str, &str, &str)]) -> SqlitePool {
        let pool = crate::storage::connect(&dir.join(LIVE_DB)).await.unwrap();
        seed_identity(&pool, SUP).await;
        exec(
            &pool,
            "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
             VALUES(?, ?, 'ferryx', 'github.com/o/ferryx', ?)",
            &[PROJECT, SUP, NOW],
        )
        .await;
        for &(lane, goal, host) in goals {
            let request = ferryx_hub_core::supervisor::dispatch_request_id(goal, 1, 1);
            let git_dir = format!("/repo/{lane}");
            exec(
                &pool,
                "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                     last_activity_at, host_id)
                 VALUES(?, 'Lane', 'lead', '/tmp', 'lead', 'working', 'file a', ?, ?)",
                &[lane, NOW, host],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO lane_goal(lane_key, updated_at) VALUES(?, ?)",
                &[lane, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal,
                     created_at, updated_at)
                 VALUES(?, ?, ?, ?, 'owner:u1', ?, ?)",
                &[goal, SUP, PROJECT, lane, NOW, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_execution_bindings(goal_id, kind, host_id, updated_at)
                 VALUES(?, 'pty', ?, ?)",
                &[goal, host, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id, generation,
                     instruction, state, created_at, updated_at)
                 VALUES(?, 1, 1, ?, 1, 'continue', 'ready', ?, ?)",
                &[goal, &request, NOW, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT OR IGNORE INTO supervisor_project_hosts(project_id, host_id, git_common_dir, updated_at)
                 VALUES(?, ?, ?, ?)",
                &[PROJECT, host, &git_dir, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT OR IGNORE INTO fleet_inventory_cache(host_id, sessions, updated_at) VALUES(?, '[]', ?)",
                &[host, NOW],
            )
            .await;
        }
        exec(
            &pool,
            "INSERT INTO slack_cursors(bot_id, channel_id, thread_ts, last_ts, updated_at)
             VALUES('B1', 'C1', '', ?, ?)",
            &[SEEN[2], NOW],
        )
        .await;
        exec(
            &pool,
            "CREATE TABLE IF NOT EXISTS slack_inbound_seen (id TEXT PRIMARY KEY NOT NULL, seen_at TEXT NOT NULL)",
            &[],
        )
        .await;
        for ts in SEEN {
            exec(
                &pool,
                "INSERT INTO slack_inbound_seen(id, seen_at) VALUES(?, ?)",
                &[&format!("C1/{ts}"), NOW],
            )
            .await;
        }
        exec(
            &pool,
            "INSERT INTO supervisor_event_cursors(consumer, last_seq, updated_at) VALUES('wakes', 7, ?)",
            &[NOW],
        )
        .await;
        // Sidebar lane rows in both key formats: a legacy one and two machine-qualified ones, one
        // of them ordered under a group section of another machine.
        for (key, section, state) in LANE_ROWS {
            exec(
                &pool,
                "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state,
                     position, revision, updated_at, created_at)
                 VALUES(?, ?, '/code/ferryx', ?, 0, 1, ?, ?)",
                &[key, section, state, NOW, NOW],
            )
            .await;
        }
        pool
    }

    /// `(worktree_key, workspace_id, state)` of the lane rows every source hub holds.
    const LANE_ROWS: [(&str, &str, &str); 3] = [
        ("w:ferryx/polish", "ferryx", "pinned"),
        ("w:machine-a~ferryx/polish", "machine-a~ferryx", "pinned"),
        (
            "p:machine-b~ws-1/code/ferryx",
            "machine-a~ferryx",
            "archived",
        ),
    ];

    struct Fixture {
        root: PathBuf,
        archive: PathBuf,
        checkpoint_id: String,
        memory_head: String,
        profile: Vec<u8>,
    }

    /// Machine-a exports its hub through [`crate::checkpoint::export`]. `remote` configures
    /// `memory.sync.remote` in the profile, so the memory is recorded instead of bundled.
    async fn fixture(name: &str, goals: &[(&str, &str, &str)], remote: bool) -> Fixture {
        fixture_naming_provider(name, goals, remote, None).await
    }

    /// [`fixture`] with the exporter's provider set before the archive is written, so the archive
    /// under test comes from the real writer instead of hand-edited bytes.
    async fn fixture_naming_provider(
        name: &str,
        goals: &[(&str, &str, &str)],
        remote: bool,
        provider: Option<crate::checkpoint::ProviderCoordinates>,
    ) -> Fixture {
        let root = temp_root(name);
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let pool = source_hub(&source, goals).await;
        let memory_root = source.join("memory-agents");
        let (memory_head, profile) = if remote {
            let remote = source.join("memory-remote");
            let head = memory_source(&remote);
            let profile = serde_json::json!({
                "memory": {"agent": SUPERVISOR_MEMORY_AGENT, "sync": {"remote": remote}}
            });
            (head, format!("{profile}\n"))
        } else {
            let repo = memory_agent_dir(&memory_root, SUPERVISOR_MEMORY_AGENT).join("repo");
            let head = memory_source(&repo);
            (
                head,
                crate::supervisor::legacy_profile::memory_identity_config(),
            )
        };
        let profile_path = source.join(".omo").join("omo.jsonc");
        fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        fs::write(&profile_path, &profile).unwrap();
        let env = source.join("env");
        fs::write(
            &env,
            b"FERRYX_HUB_DB=/Users/a/.ferryx/hub/hub.sqlite\nSLACK_BOT_TOKEN=xoxb-secret\n",
        )
        .unwrap();
        // Machine-local provider sessions: never part of a checkpoint.
        fs::write(
            source.join("mhc-supervisor-sessions.json"),
            br#"{"lead":"stale-session"}"#,
        )
        .unwrap();

        let archive = root.join("checkpoint.tar.zst");
        let mut request = ExportRequest::new(
            source.clone(),
            "machine-a".to_owned(),
            archive.clone(),
            default_private_writer(),
        );
        request.paired = vec![paired("mac-b", "machine-b"), paired("mac-c", "machine-c")];
        request.env_file = Some(env);
        request.profile_omo_jsonc = Some(profile_path);
        request.memory_root = Some(memory_root);
        request.provider = provider;
        let exported = export(&pool, &request).await.unwrap();
        crate::storage::close_fully(&pool).await;
        Fixture {
            root,
            archive,
            checkpoint_id: exported.checkpoint_id,
            memory_head,
            profile: profile.into_bytes(),
        }
    }

    /// Import options for a target machine rooted at `root` with its hub in `hub`.
    fn options(root: &Path, hub: &Path, now_ts: i64) -> ImportOptions {
        ImportOptions {
            memory_root: root.join("memory-agents"),
            env_file: hub.join("env"),
            profile_omo_jsonc: Some(profile_path(root)),
            now_ts,
            write_private: default_private_writer(),
        }
    }

    fn profile_path(root: &Path) -> PathBuf {
        root.join("profile").join(".omo").join("omo.jsonc")
    }

    fn memory_repo(root: &Path) -> PathBuf {
        memory_agent_dir(&root.join("memory-agents"), SUPERVISOR_MEMORY_AGENT).join("repo")
    }

    async fn open_target(hub: &Path) -> SqlitePool {
        open_with_staged_swap(&hub.join(LIVE_DB), 1_800_000_000)
            .await
            .unwrap()
    }

    async fn host_of(pool: &SqlitePool, table: &str, key_sql: &str, key: &str) -> String {
        sqlx::query_scalar(&format!("SELECT host_id FROM {table} WHERE {key_sql} = ?"))
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn round_trip_preserves_goal_identity_memory_and_starts_fresh_sessions() {
        let fx = fixture("round-trip", &[("lane-a", G1, "local")], false).await;
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        assert!(files.keys().all(|name| !name.contains("sessions")));
        let hub = fx.root.join("hub");
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();

        assert_eq!(outcome.checkpoint_id, fx.checkpoint_id);
        assert_eq!(outcome.supervisor_id.as_deref(), Some(SUP));
        assert_eq!(outcome.memory, MemoryRestore::Bundle);
        assert!(outcome.unmapped_hosts.is_empty());
        assert_eq!(outcome.profile, Some(profile_path(&fx.root)));
        assert_eq!(fs::read(profile_path(&fx.root)).unwrap(), fx.profile);
        assert!(
            !hub.join("mhc-supervisor-sessions.json").exists(),
            "sessions start fresh"
        );
        let staging: Vec<_> = fs::read_dir(&hub)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".checkpoint-staging-")
            })
            .collect();
        assert!(staging.is_empty(), "staging dir is removed");

        let pool = open_target(&hub).await;
        let identity: (String, String, String) = sqlx::query_as(
            "SELECT supervisor_id, owner_principal, memory_name FROM supervisor_identity",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            identity,
            (
                SUP.to_owned(),
                "owner:u1".to_owned(),
                "ferryx-supervisor".to_owned()
            )
        );
        let goal: (String, String) =
            sqlx::query_as("SELECT lane_key, run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(G1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(goal, ("lane-a".to_owned(), "ready".to_owned()));
        assert_eq!(
            host_of(&pool, "lanes", "key", "lane-a").await,
            LOCAL_HOST_ID
        );
        crate::storage::close_fully(&pool).await;

        let repo = memory_repo(&fx.root);
        assert!(repo.ends_with("ferryx-supervisor-d08240e6/repo"));
        let repo = repo.to_str().unwrap().to_owned();
        assert_eq!(git_ok(&["-C", &repo, "rev-parse", "HEAD"]), fx.memory_head);
        assert_eq!(
            git_ok(&["-C", &repo, "config", "omo.agentid"]),
            "ferryx-supervisor-d08240e6"
        );
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// `lane_lifecycles` travels in a checkpoint unchanged: no host-id rewrite touches it, so a
    /// machine-qualified key and its section id come back byte-identical on another machine.
    #[tokio::test]
    async fn a_round_trip_keeps_machine_qualified_lane_keys_and_sections() {
        let fx = fixture("lane-keys", &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        import(
            &fx.archive,
            &hub,
            "machine-b",
            &[paired("paired-a", "machine-a")],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        let pool = open_target(&hub).await;
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT worktree_key, workspace_id, state FROM lane_lifecycles ORDER BY worktree_key",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let mut expected: Vec<(String, String, String)> = LANE_ROWS
            .iter()
            .map(|(key, section, state)| (key.to_string(), section.to_string(), state.to_string()))
            .collect();
        expected.sort();
        assert_eq!(rows, expected);
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn a_recorded_sync_remote_is_pulled_instead_of_a_bundle() {
        let fx = fixture("remote", &[("lane-a", G1, "local")], true).await;
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        assert!(!files.contains_key(ARCHIVE_MEMORY_BUNDLE));
        let hub = fx.root.join("hub");
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        let remote = fx.root.join("source").join("memory-remote");
        assert_eq!(
            outcome.memory,
            MemoryRestore::Remote(remote.to_str().unwrap().to_owned())
        );
        let repo = memory_repo(&fx.root);
        assert_eq!(
            git_ok(&["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"]),
            fx.memory_head
        );
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn local_and_paired_host_ids_map_in_both_directions() {
        let goals = [("lane-a", G1, "local"), ("lane-b", G2, "mac-b")];
        let fx = fixture("map", &goals, false).await;

        // Back on machine-a: its own rows become local, machine-b's become machine-a's pairing.
        let (root_a, hub_a) = (fx.root.join("a"), fx.root.join("hub-a"));
        let paired_a = [paired("paired-b", "machine-b")];
        let outcome = import(
            &fx.archive,
            &hub_a,
            "machine-a",
            &paired_a,
            options(&root_a, &hub_a, 1_800_000_000),
        )
        .await
        .unwrap();
        assert!(outcome.unmapped_hosts.is_empty() && outcome.held_goals.is_empty());
        let pool = open_target(&hub_a).await;
        for (table, key_sql, key, expected) in [
            ("lanes", "key", "lane-a", "local"),
            ("lanes", "key", "lane-b", "paired-b"),
            ("supervisor_execution_bindings", "goal_id", G1, "local"),
            ("supervisor_execution_bindings", "goal_id", G2, "paired-b"),
            (
                "supervisor_project_hosts",
                "git_common_dir",
                "/repo/lane-a",
                "local",
            ),
            (
                "supervisor_project_hosts",
                "git_common_dir",
                "/repo/lane-b",
                "paired-b",
            ),
        ] {
            assert_eq!(
                host_of(&pool, table, key_sql, key).await,
                expected,
                "{table} {key}"
            );
        }
        let cached: Vec<String> =
            sqlx::query_scalar("SELECT host_id FROM fleet_inventory_cache ORDER BY host_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(cached, ["local", "paired-b"]);
        crate::storage::close_fully(&pool).await;

        // On machine-b: 'local' of machine-a becomes b's pairing of a, and b's own rows local.
        let (root_b, hub_b) = (fx.root.join("b"), fx.root.join("hub-b"));
        let paired_b = [paired("paired-a", "machine-a")];
        import(
            &fx.archive,
            &hub_b,
            "machine-b",
            &paired_b,
            options(&root_b, &hub_b, 1_800_000_000),
        )
        .await
        .unwrap();
        let pool = open_target(&hub_b).await;
        assert_eq!(host_of(&pool, "lanes", "key", "lane-a").await, "paired-a");
        assert_eq!(host_of(&pool, "lanes", "key", "lane-b").await, "local");
        assert_eq!(
            host_of(&pool, "supervisor_execution_bindings", "goal_id", G1).await,
            "paired-a"
        );
        assert_eq!(
            host_of(&pool, "supervisor_execution_bindings", "goal_id", G2).await,
            "local"
        );
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A goal's state, the refs of its open blocks, how many notices and ready dispatches it has.
    async fn goal_state(pool: &SqlitePool, goal: &str) -> (String, Vec<String>, i64, i64) {
        let state = sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal)
            .fetch_one(pool)
            .await
            .unwrap();
        let blocks = sqlx::query_scalar(
            "SELECT ref FROM work_blocks WHERE goal_id = ? AND closed_at_ms IS NULL",
        )
        .bind(goal)
        .fetch_all(pool)
        .await
        .unwrap();
        let notices = sqlx::query_scalar("SELECT COUNT(*) FROM work_outbox WHERE goal_id = ?")
            .bind(goal)
            .fetch_one(pool)
            .await
            .unwrap();
        let dispatch = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready'",
        )
        .bind(goal)
        .fetch_one(pool)
        .await
        .unwrap();
        (state, blocks, notices, dispatch)
    }

    /// A staged copy made by a build without the work core: one goal it had paused for an
    /// unmapped host.
    async fn old_shape_database(path: &Path) {
        let pool = ferryx_hub_work::testkit::old_database(path).await.unwrap();
        seed_identity(&pool, SUP).await;
        let request = ferryx_hub_core::supervisor::dispatch_request_id(G1, 1, 1);
        for (sql, binds) in [
            ("INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
              VALUES(?, ?, 'ferryx', 'github.com/o/ferryx', ?)", vec![PROJECT, SUP, NOW]),
            ("INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                  last_activity_at, host_id)
              VALUES('lane-s', 'Lane', 'lead', '/tmp', 'lead', 'blocked', 'file a', ?, 'machine:machine-c')", vec![NOW]),
            ("INSERT INTO lane_goal(lane_key, updated_at) VALUES('lane-s', ?)", vec![NOW]),
            ("INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal,
                  run_state, state_detail, held_from, held_detail, created_at, updated_at)
              VALUES(?, ?, ?, 'lane-s', 'owner:u1', 'paused', 'REMOTE_HOST_UNMAPPED', 'ready',
                     'REMOTE_HOST_UNMAPPED', ?, ?)", vec![G1, SUP, PROJECT, NOW, NOW]),
            ("INSERT INTO supervisor_execution_bindings(goal_id, kind, host_id, updated_at)
              VALUES(?, 'pty', 'machine:machine-c', ?)", vec![G1, NOW]),
            ("INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id, generation,
                  instruction, state, claimed_at, created_at, updated_at)
              VALUES(?, 1, 1, ?, 1, 'continue', 'released', ?, ?, ?)", vec![G1, &request, NOW, NOW, NOW]),
        ] {
            exec(&pool, sql, &binds).await;
        }
        crate::storage::close_fully(&pool).await;
    }

    #[tokio::test]
    async fn an_old_checkpoint_is_converted_once_and_its_unmapped_goal_told_once() {
        let root = temp_root("old-shape");
        let unpacked = root.join("unpacked.sqlite");
        old_shape_database(&unpacked).await;
        let original = fs::read(&unpacked).unwrap();
        let staged = root.join(INCOMING_TMP);

        // The second run stands for one that was cut off after staging and started again.
        for _ in 0..2 {
            stage_database(
                &unpacked,
                &staged,
                "machine-a",
                "machine-b",
                &[],
                1_800_000_000,
            )
            .await
            .unwrap();
        }

        assert_eq!(
            fs::read(&unpacked).unwrap(),
            original,
            "the archive copy is only read"
        );
        let pool = crate::storage::connect(&staged).await.unwrap();
        let (state, blocks, notices, _) = goal_state(&pool, G1).await;
        assert_eq!(
            (state.as_str(), blocks, notices),
            ("awaiting_owner", vec![REMOTE_HOST_UNMAPPED.to_owned()], 1)
        );

        let mapped = map_host_ids(
            &pool,
            "machine-a",
            &[paired("paired-c", "machine-c")],
            1_800_000_100,
        )
        .await
        .unwrap();

        assert_eq!(mapped.restored_goals, [G1]);
        let (state, blocks, notices, dispatch) = goal_state(&pool, G1).await;
        assert_eq!((state.as_str(), blocks, notices), ("ready", Vec::new(), 1));
        assert_eq!(dispatch, 1, "the queue sends it again");
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_unmapped_host_holds_its_goal_visibly_until_that_machine_is_paired() {
        // `stranger` is neither local nor paired on machine-a: export marks it unmapped.
        let goals = [
            ("lane-a", G1, "local"),
            ("lane-c", G2, "mac-c"),
            ("lane-s", G3, "stranger"),
        ];
        let fx = fixture("unmapped", &goals, false).await;
        let hub = fx.root.join("hub");
        // The same archive twice: the goal is held once and told once.
        import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.unmapped_hosts,
            ["machine:machine-c", "unmapped:stranger"]
        );
        assert_eq!(outcome.held_goals, [G2, G3]);
        let status: serde_json::Value =
            serde_json::from_slice(&fs::read(hub.join(IMPORT_STATUS_FILE)).unwrap()).unwrap();
        assert_eq!(
            status["unmapped_hosts"],
            serde_json::json!(["machine:machine-c", "unmapped:stranger"])
        );
        assert_eq!(status["source_machine_id"], "machine-a");

        let pool = open_target(&hub).await;
        let source: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(crate::cron_pin::IMPORT_SOURCE_KEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source, "machine-a", "the import records its source machine");
        let extracted = fx.root.join("extracted.sqlite");
        let manifest = extract_database(&fx.archive, &extracted).unwrap();
        assert_eq!(manifest.source_machine_id, "machine-a");
        assert!(extracted.exists(), "the database alone is extracted");
        // Held by one owner block each; nothing is superseded or typed.
        assert_eq!(
            goal_state(&pool, G2).await,
            (
                "awaiting_owner".to_owned(),
                vec![REMOTE_HOST_UNMAPPED.to_owned()],
                1,
                1
            )
        );
        // Never redirected: the binding still names the remote machine, not another pane.
        assert_eq!(
            host_of(&pool, "supervisor_execution_bindings", "goal_id", G2).await,
            "machine:machine-c"
        );
        assert_eq!(
            host_of(&pool, "lanes", "key", "lane-s").await,
            "unmapped:stranger"
        );
        let mapped_goal: String =
            sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(G1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mapped_goal, "ready");

        // Once machine-c is paired, the next mapping pass maps it and lifts the hold.
        let later = map_host_ids(
            &pool,
            "machine-a",
            &[paired("paired-c", "machine-c")],
            1_800_000_100,
        )
        .await
        .unwrap();
        assert_eq!(
            later.unmapped_hosts,
            ["unmapped:stranger"],
            "no machine id to map it by"
        );
        assert_eq!(later.held_goals, [G3]);
        assert_eq!(later.restored_goals, [G2]);
        assert_eq!(
            goal_state(&pool, G2).await,
            ("ready".to_owned(), Vec::new(), 1, 1)
        );
        assert_eq!(host_of(&pool, "lanes", "key", "lane-c").await, "paired-c");
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A journal a cut-off conversion left beside the staging file is not replayed into the copy.
    #[tokio::test]
    async fn a_leftover_hot_journal_does_not_reach_the_new_staged_copy() {
        let root = temp_root("hot-journal");
        let unpacked = root.join("unpacked.sqlite");
        old_shape_database(&unpacked).await;
        let staged = root.join(INCOMING_TMP);
        fs::copy(&unpacked, &staged).unwrap();
        let pool = open_staged(&staged).await.unwrap();
        // The cut run had committed this much: its next journal holds these pages as "original".
        exec(&pool, "UPDATE lanes SET title = 'from the cut run'", &[]).await;
        let mut conn = pool.acquire().await.unwrap();
        for sql in [
            "PRAGMA cache_size = 1",
            "PRAGMA cache_spill = 1",
            "BEGIN IMMEDIATE",
            "CREATE TABLE cut(b BLOB)",
            "UPDATE lanes SET title = 'uncommitted'",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
             INSERT INTO cut SELECT randomblob(2000) FROM n",
        ] {
            sqlx::query(sql).execute(&mut *conn).await.unwrap();
        }
        let journal = suffixed(&staged, "-journal");
        let hot = fs::read(&journal).unwrap();
        sqlx::query("ROLLBACK").execute(&mut *conn).await.unwrap();
        drop(conn);
        pool.close().await;
        fs::write(&journal, hot).unwrap();

        stage_database(
            &unpacked,
            &staged,
            "machine-a",
            "machine-b",
            &[],
            1_800_000_000,
        )
        .await
        .unwrap();

        let pool = crate::storage::connect(&staged).await.unwrap();
        let check: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        let title: String = sqlx::query_scalar("SELECT title FROM lanes WHERE key = 'lane-s'")
            .fetch_one(&pool)
            .await
            .unwrap();
        crate::storage::close_fully(&pool).await;
        assert_eq!((check.as_str(), title.as_str()), ("ok", "Lane"));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A goal the owner had paused, on a host nobody knows: two blocks, one notice, and an
    /// import repeated after the notice went out does not send it again.
    #[tokio::test]
    async fn an_owner_paused_goal_on_an_unknown_host_is_told_once() {
        let root = temp_root("paused-unknown");
        let unpacked = root.join("unpacked.sqlite");
        old_shape_database(&unpacked).await;
        let pool = open_staged(&unpacked).await.unwrap();
        exec(
            &pool,
            "UPDATE supervisor_goals SET held_detail = NULL, state_detail = NULL WHERE goal_id = ?",
            &[G1],
        )
        .await;
        pool.close().await;
        let staged = root.join(INCOMING_TMP);
        stage_database(
            &unpacked,
            &staged,
            "machine-a",
            "machine-b",
            &[],
            1_800_000_000,
        )
        .await
        .unwrap();
        let pool = crate::storage::connect(&staged).await.unwrap();
        let (_, blocks, notices, _) = goal_state(&pool, G1).await;
        assert_eq!((blocks.len(), notices), (2, 1), "{blocks:?}");
        exec(&pool, "UPDATE work_outbox SET accepted_at_ms = 1", &[]).await;
        crate::storage::close_fully(&pool).await;
        let again = root.join("again.sqlite");
        stage_database(
            &unpacked,
            &again,
            "machine-a",
            "machine-b",
            &[],
            1_800_000_000,
        )
        .await
        .unwrap();

        let pool = crate::storage::connect(&again).await.unwrap();
        ferryx_hub_work::store::keep_accepted_notices(&pool, staged.to_str().unwrap())
            .await
            .unwrap();
        let unsent: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM work_outbox WHERE accepted_at_ms IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        crate::storage::close_fully(&pool).await;
        assert_eq!(unsent, 0);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The same archive imported again after the hub opened the first one: the notice that went
    /// out stays accepted.
    #[tokio::test]
    async fn a_repeated_import_after_an_open_does_not_send_an_accepted_notice_again() {
        let fx = fixture("resend", &[("lane-s", G3, "stranger")], false).await;
        let hub = fx.root.join("hub");
        let live = hub.join(LIVE_DB);
        for now in [1_800_000_000, 1_800_000_100] {
            import(
                &fx.archive,
                &hub,
                "machine-a",
                &[],
                options(&fx.root, &hub, now),
            )
            .await
            .unwrap();
            let pool = open_with_staged_swap(&live, now + 50).await.unwrap();
            let unsent: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM work_outbox WHERE accepted_at_ms IS NULL")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(unsent, i64::from(now == 1_800_000_000), "{now}");
            exec(&pool, "UPDATE work_outbox SET accepted_at_ms = 1", &[]).await;
            crate::storage::close_fully(&pool).await;
        }
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn a_target_holding_another_supervisor_is_refused_and_an_archived_one_is_fresh() {
        let fx = fixture("identity", &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        fs::create_dir_all(&hub).unwrap();
        let pool = crate::storage::connect(&hub.join(LIVE_DB)).await.unwrap();
        seed_identity(&pool, OTHER_SUP).await;
        crate::storage::close_fully(&pool).await;

        let error = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), SUPERVISOR_IDENTITY_MISMATCH);
        assert!(!hub.join(INCOMING_DB).exists(), "nothing staged");
        assert!(!hub.join("env").exists(), "no secret installed");
        assert!(!profile_path(&fx.root).exists(), "no profile installed");
        assert!(!memory_repo(&fx.root).exists(), "no memory restored");

        // The same supervisor is accepted.
        let same = fx.root.join("hub-same");
        fs::create_dir_all(&same).unwrap();
        let pool = crate::storage::connect(&same.join(LIVE_DB)).await.unwrap();
        seed_identity(&pool, SUP).await;
        crate::storage::close_fully(&pool).await;
        import(
            &fx.archive,
            &same,
            "machine-a",
            &[],
            options(&fx.root.join("same"), &same, 1_800_000_000),
        )
        .await
        .unwrap();

        // An archived target (a pre-lease copy exists) counts as fresh.
        fs::write(hub.join("hub.sqlite.pre-lease-1799999999"), b"").unwrap();
        import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        assert!(hub.join(INCOMING_DB).exists());
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn an_archive_over_the_budget_is_refused() {
        let root = temp_root("too-large");
        let archive = root.join("big.tar.zst");
        let file = fs::File::create(&archive).unwrap();
        file.set_len(CHECKPOINT_MAX_COMPRESSED_BYTES + 1).unwrap();
        drop(file);
        let hub = root.join("hub");
        let error = import(
            &archive,
            &hub,
            "machine-a",
            &[],
            options(&root, &hub, 1_800_000_000),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), CHECKPOINT_TOO_LARGE);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn secrets_are_owner_only_after_import() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture("secrets", &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        fs::create_dir_all(&hub).unwrap();
        fs::write(hub.join("env"), b"OLD=1\n").unwrap();
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        assert_eq!(outcome.secrets, [hub.join("env")]);
        for path in [hub.join("env"), profile_path(&fx.root)] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
        let env = crate::hub_env::parse_env_file(&fs::read_to_string(hub.join("env")).unwrap());
        assert_eq!(
            env.get("SLACK_BOT_TOKEN").map(String::as_str),
            Some("xoxb-secret")
        );
        assert_eq!(
            env.get("OLD").map(String::as_str),
            Some("1"),
            "local keys stay"
        );
        assert!(
            !env.contains_key("FERRYX_HUB_DB"),
            "machine-local keys never travel"
        );
        assert_eq!(
            fs::read(hub.join("env.pre-move-1800000000")).unwrap(),
            b"OLD=1\n"
        );
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// The merged file replaces what was read, so no other save may run in between.
    #[test]
    fn installing_the_env_holds_the_lock_other_saves_take() {
        let root = temp_root("env-lock");
        let env_file = root.join("hub").join("env");
        let lock_path = suffixed(&env_file, ".lock");
        let writer: PrivateFileWriter = Arc::new(move |path: &Path, bytes: &[u8]| {
            let lock = fs::File::open(&lock_path)?;
            assert!(lock.try_lock().is_err(), "the env file is not locked");
            write_private_file(path, bytes)
        });
        let env = BTreeMap::from([("KEY".to_owned(), "1".to_owned())]);
        install_env(&env, &env_file, &writer, 1, &mut Undo::default()).unwrap();
        assert_eq!(crate::hub_env::read_env_file_at(&env_file), env);
        fs::remove_dir_all(root).unwrap();
    }

    /// Windows has no mode bits: the caller's writer applies the owner-only ACL. Import must
    /// create every secret through that callback, as a new file, and nowhere else.
    #[cfg(windows)]
    #[tokio::test]
    async fn secrets_are_created_through_the_private_writer_on_windows() {
        let fx = fixture("secrets-win", &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        let created = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let seen = Arc::clone(&created);
        let writer: PrivateFileWriter = Arc::new(move |path: &Path, bytes: &[u8]| {
            seen.lock().unwrap().push(path.to_owned());
            write_private_file(path, bytes)
        });
        let mut opts = options(&fx.root, &hub, 1_800_000_000);
        opts.write_private = writer;
        import(&fx.archive, &hub, "machine-a", &[], opts)
            .await
            .unwrap();
        let profile_incoming = profile_path(&fx.root).with_file_name("omo.jsonc.incoming");
        assert_eq!(
            *created.lock().unwrap(),
            [hub.join("env.incoming"), profile_incoming]
        );
        let env = crate::hub_env::parse_env_file(&fs::read_to_string(hub.join("env")).unwrap());
        assert_eq!(
            env.get("SLACK_BOT_TOKEN").map(String::as_str),
            Some("xoxb-secret")
        );
        // The private creation path never overwrites: an existing file is an error.
        let error = write_private_file(&hub.join("env"), b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// Identity rows and goal ids of a hub database: its logical content.
    async fn hub_rows(pool: &SqlitePool) -> (Vec<String>, Vec<String>) {
        let identity: Vec<String> = sqlx::query_scalar(
            "SELECT supervisor_id FROM supervisor_identity ORDER BY supervisor_id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let goals: Vec<String> =
            sqlx::query_scalar("SELECT goal_id FROM supervisor_goals ORDER BY goal_id")
                .fetch_all(pool)
                .await
                .unwrap();
        (identity, goals)
    }

    /// A target hub holding only the supervisor identity, with an import staged next to it.
    async fn staged_target(name: &str) -> (Fixture, PathBuf) {
        let fx = fixture(name, &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        fs::create_dir_all(&hub).unwrap();
        let pool = crate::storage::connect(&hub.join(LIVE_DB)).await.unwrap();
        seed_identity(&pool, SUP).await;
        crate::storage::close_fully(&pool).await;
        import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        (fx, hub)
    }

    #[tokio::test]
    async fn a_staged_import_swaps_only_at_the_next_open() {
        let (fx, hub) = staged_target("swap").await;
        let live = hub.join(LIVE_DB);
        assert!(hub.join(INCOMING_DB).exists());
        assert!(!hub.join(INCOMING_TMP).exists());
        // Import left the live database's content alone.
        let pool = crate::storage::connect(&live).await.unwrap();
        assert_eq!(hub_rows(&pool).await, (vec![SUP.to_owned()], Vec::new()));
        crate::storage::close_fully(&pool).await;

        let pool = open_with_staged_swap(&live, 1_800_000_050).await.unwrap();
        assert_eq!(
            hub_rows(&pool).await,
            (vec![SUP.to_owned()], vec![G1.to_owned()]),
            "the imported database is live after the open"
        );
        crate::storage::close_fully(&pool).await;
        assert!(!hub.join(INCOMING_DB).exists());
        let kept = hub.join("hub.sqlite.pre-move-1800000050");
        assert!(kept.exists(), "the old database is kept");
        assert_eq!(swap_leftovers(&hub), Vec::<String>::new());
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// The working files a finished swap leaves none of.
    fn swap_leftovers(hub: &Path) -> Vec<String> {
        fs::read_dir(hub)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(MERGING_DB) || name.contains(MERGED_SUFFIX))
            .collect()
    }

    /// Gives the live database what only this machine knows: the owner's stop and a job.
    async fn stop_with_own_job(live: &Path) {
        let pool = crate::storage::connect(live).await.unwrap();
        exec(
            &pool,
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at,
                 delivery_json, machine_id)
             VALUES('mine', 'every 1h', '{}', 1, '2026-11-01T10:00:00Z', '[]', 'machine-a')",
            &[],
        )
        .await;
        let mut conn = pool.acquire().await.unwrap();
        crate::supervisor::owner_decision::say(&mut conn, true)
            .await
            .unwrap();
        drop(conn);
        crate::storage::close_fully(&pool).await;
    }

    /// Opens `live` plainly and returns its goals, having checked that it has what
    /// [`stop_with_own_job`] gave this machine.
    async fn goals_beside_own_rows(live: &Path) -> Vec<String> {
        let pool = crate::storage::connect(live).await.unwrap();
        assert!(crate::supervisor::owner_commands::is_stopped(&pool)
            .await
            .unwrap());
        let next: Option<String> =
            sqlx::query_scalar("SELECT next_run_at FROM scheduled_jobs WHERE id = 'mine'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(next.as_deref(), Some("2026-11-01T10:00:00Z"));
        let (_, goals) = hub_rows(&pool).await;
        crate::storage::close_fully(&pool).await;
        goals
    }

    /// The swap of [`staged_target`] on machine-a, ended by an error at `step`.
    async fn swap_cut_off_at(live: &Path, step: &str) {
        let here = crate::cron_pin::Pinning::of(Some("machine-a"));
        let error = swap_staged(live, 1_800_000_050, &here, &|at: &str| {
            if at == step {
                return Err(io::Error::other("cut off"));
            }
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "cut off");
    }

    /// Wherever a take-over ends early, the live database is the complete old one or the complete
    /// merged one, and the next one starts from the unmerged import again.
    #[tokio::test]
    async fn a_take_over_cut_off_at_any_step_keeps_this_machines_rows() {
        for step in ["staged", "merged", "swapped"] {
            let (fx, hub) = staged_target(&format!("cut-{step}")).await;
            let live = hub.join(LIVE_DB);
            stop_with_own_job(&live).await;
            let staged = fs::read(hub.join(INCOMING_DB)).unwrap();
            swap_cut_off_at(&live, step).await;
            assert_eq!(fs::read(hub.join(INCOMING_DB)).unwrap(), staged, "{step}");
            let goals = goals_beside_own_rows(&live).await;
            assert_eq!(goals.is_empty(), step != "swapped", "{step}");

            let here = crate::cron_pin::Pinning::of(Some("machine-a"));
            swap_staged(&live, 1_800_000_050, &here, &|_: &str| Ok(()))
                .await
                .unwrap();
            assert_eq!(goals_beside_own_rows(&live).await, [G1], "{step}");
            let pool = crate::storage::connect(&live).await.unwrap();
            let (_, _, notices, _) = goal_state(&pool, G1).await;
            crate::storage::close_fully(&pool).await;
            assert_eq!(notices, 0, "{step}: a mapped goal tells the owner nothing");
            assert!(!hub.join(INCOMING_DB).exists());
            assert_eq!(swap_leftovers(&hub), Vec::<String>::new());
            // The first backup is the database from before the take-over, also after a repeat.
            let kept = hub.join("hub.sqlite.pre-move-1800000050");
            assert!(goals_beside_own_rows(&kept).await.is_empty(), "{step}");
            fs::remove_dir_all(&fx.root).unwrap();
        }
    }

    /// The process died between the two renames, when nothing had the live name: any opener puts
    /// the merged database there, instead of creating an empty one.
    #[tokio::test]
    async fn an_open_finishes_a_swap_that_died_between_its_renames() {
        let (fx, hub) = staged_target("half-swap").await;
        let live = hub.join(LIVE_DB);
        stop_with_own_job(&live).await;
        swap_cut_off_at(&live, "merged").await;
        let kept = hub.join("hub.sqlite.pre-move-1800000050");
        fs::rename(&live, &kept).unwrap();
        fs::write(hub.join("hub.sqlite-wal"), b"old wal").unwrap();
        assert_eq!(goals_beside_own_rows(&live).await, [G1]);
        assert_eq!(fs::read(suffixed(&kept, "-wal")).unwrap(), b"old wal");
        assert_eq!(swap_leftovers(&hub), Vec::<String>::new());
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A staged file that cannot be merged is an error that leaves the live database in use.
    #[tokio::test]
    async fn an_unusable_staged_database_leaves_the_live_one() {
        let (fx, hub) = staged_target("unusable").await;
        let live = hub.join(LIVE_DB);
        stop_with_own_job(&live).await;
        fs::write(hub.join(INCOMING_DB), [b'x'; 4096]).unwrap();
        assert!(open_with_staged_swap(&live, 1_800_000_050).await.is_err());
        assert!(goals_beside_own_rows(&live).await.is_empty());
        assert_eq!(swap_leftovers(&hub), Vec::<String>::new());
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// `ferryx-cli mcp` opens the database beside the daemon with a plain open: it must never
    /// swap the staged file in under the daemon's pool.
    #[tokio::test]
    async fn a_plain_open_leaves_the_staged_import_in_place() {
        let (fx, hub) = staged_target("plain-open").await;
        let staged = fs::read(hub.join(INCOMING_DB)).unwrap();
        let pool = crate::storage::connect(&hub.join(LIVE_DB)).await.unwrap();
        assert_eq!(hub_rows(&pool).await, (vec![SUP.to_owned()], Vec::new()));
        crate::storage::close_fully(&pool).await;
        assert_eq!(
            fs::read(hub.join(INCOMING_DB)).unwrap(),
            staged,
            "still staged, unchanged"
        );
        let kept = fs::read_dir(&hub)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().contains(".pre-move-"));
        assert!(!kept, "no swap happened");
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[test]
    fn a_failed_swap_puts_the_old_database_back() {
        let hub = temp_root("swap-rollback");
        let (live, merged) = (hub.join(LIVE_DB), hub.join("hub.sqlite.merged-1800000070"));
        fs::write(&live, b"old db").unwrap();
        fs::write(hub.join("hub.sqlite-wal"), b"old wal").unwrap();
        fs::write(&merged, b"new db").unwrap();
        let fail = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::other("forced install failure"))
        };
        let error = swap_in(&live, &merged, "1800000070", &fail).unwrap_err();
        assert_eq!(error.to_string(), "forced install failure");
        assert_eq!(fs::read(&live).unwrap(), b"old db");
        assert_eq!(fs::read(hub.join("hub.sqlite-wal")).unwrap(), b"old wal");
        assert_eq!(fs::read(&merged).unwrap(), b"new db");
        assert!(!hub.join("hub.sqlite.pre-move-1800000070").exists());
        assert!(!hub.join("hub.sqlite.pre-move-1800000070-wal").exists());
        fs::remove_dir_all(&hub).unwrap();
    }

    /// The merge and the swap run while the open lock [`crate::storage::connect`] takes is held, so
    /// no opener writes or migrates a database that is being replaced: a second handle cannot take
    /// that lock at any step, and after the swap it can.
    #[tokio::test]
    async fn the_swap_runs_under_the_open_lock() {
        let (fx, hub) = staged_target("swap-lock").await;
        let lock_path = hub.join("hub.sqlite.open-lock");
        let locked = || {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
        };
        let here = crate::cron_pin::Pinning::of(Some("machine-a"));
        let steps = std::sync::Mutex::new(Vec::new());
        swap_staged(&hub.join(LIVE_DB), 1_800_000_080, &here, &|at: &str| {
            steps.lock().unwrap().push((at.to_owned(), locked()));
            Ok(())
        })
        .await
        .unwrap();
        let held = ["staged", "merged", "swapped"].map(|step| (step.to_owned(), true));
        assert_eq!(*steps.lock().unwrap(), held);
        assert!(!locked(), "the lock is released after the swap");
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A hand-built archive whose manifest lists machine-local env keys: import drops them,
    /// whatever the manifest says.
    #[tokio::test]
    async fn machine_local_env_keys_in_a_hand_built_archive_are_dropped() {
        let fx = fixture("hand-env", &[("lane-a", G1, "local")], false).await;
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        let mut manifest: CheckpointManifest =
            serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        manifest.env_keys = vec![
            "FERRYX_HUB_DB".to_owned(),
            "FERRYX_HUB_WEB_ROOT".to_owned(),
            "SLACK_BOT_TOKEN".to_owned(),
        ];
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let env = b"FERRYX_HUB_DB=/Users/a/.ferryx/hub/hub.sqlite\nFERRYX_HUB_WEB_ROOT=/Users/a/web\nSLACK_BOT_TOKEN=xoxb-hand\n";
        let mut entries: Vec<(&str, &[u8])> = vec![
            (ARCHIVE_MANIFEST, manifest.as_slice()),
            (ARCHIVE_ENV, env.as_slice()),
        ];
        for (name, data) in &files {
            if name != ARCHIVE_MANIFEST && name != ARCHIVE_ENV {
                entries.push((name.as_str(), data.as_slice()));
            }
        }
        let archive = fx.root.join("hand.tar.zst");
        fs::write(&archive, build_archive(&entries).unwrap()).unwrap();
        let hub = fx.root.join("hub");
        import(
            &archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        let env = crate::hub_env::parse_env_file(&fs::read_to_string(hub.join("env")).unwrap());
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["SLACK_BOT_TOKEN"]
        );
        assert_eq!(env["SLACK_BOT_TOKEN"], "xoxb-hand");
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A small archive expanding past the decompressed bound is refused, even through an
    /// entry import never reads, and nothing past the bound reaches the disk.
    #[test]
    fn an_archive_expanding_past_the_bound_is_refused() {
        let root = temp_root("bomb");
        let zeros = vec![0u8; 1024 * 1024];
        let archive = root.join("bomb.tar.zst");
        let bytes = build_archive(&[("padding.bin", zeros.as_slice())]).unwrap();
        assert!((bytes.len() as u64) < 64 * 1024, "compresses small");
        fs::write(&archive, bytes).unwrap();
        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let error = match unpack_with_limit(&archive, &staging, 64 * 1024) {
            Ok(_) => panic!("a bomb was unpacked"),
            Err(error) => error,
        };
        assert_eq!(error.code(), CHECKPOINT_TOO_LARGE);
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The production `unpack` bounds the decompressed stream at
    /// [`CHECKPOINT_MAX_ARCHIVE_BYTES`]: an archive expanding just past it is refused. The
    /// archive is a tar header frame followed by one 1 MiB zstd frame of zeros repeated (a
    /// decoder reads concatenated frames as one stream), so the test never holds 512 MiB.
    #[test]
    fn unpack_refuses_an_archive_just_past_the_production_bound() {
        const CHUNK: u64 = 1024 * 1024;
        assert_eq!(CHECKPOINT_MAX_ARCHIVE_BYTES % CHUNK, 0);
        let root = temp_root("prod-bound");
        let zeros = |len: u64| zstd::stream::encode_all(io::repeat(0).take(len), 3).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_path("padding.bin").unwrap();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(CHECKPOINT_MAX_ARCHIVE_BYTES);
        header.set_mode(0o600);
        header.set_mtime(0);
        header.set_cksum();
        let mut bytes = zstd::stream::encode_all(&header.as_bytes()[..], 3).unwrap();
        let chunk = zeros(CHUNK);
        for _ in 0..CHECKPOINT_MAX_ARCHIVE_BYTES / CHUNK {
            bytes.extend_from_slice(&chunk);
        }
        // The two zero blocks that end a tar archive.
        bytes.extend_from_slice(&zeros(1024));
        assert!(
            (bytes.len() as u64) < CHECKPOINT_MAX_COMPRESSED_BYTES,
            "compresses small"
        );
        let archive = root.join("just-past.tar.zst");
        fs::write(&archive, bytes).unwrap();
        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let error = match unpack(&archive, &staging) {
            Ok(_) => panic!("an archive past the bound was unpacked"),
            Err(error) => error,
        };
        assert_eq!(error.code(), CHECKPOINT_TOO_LARGE, "{error}");
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_database_copies_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture("staged-mode", &[("lane-a", G1, "local")], false).await;
        let staging = fx.root.join("staging");
        create_private_dir(&staging).unwrap();
        let unpacked = unpack(&fx.archive, &staging).unwrap();
        let hub = fx.root.join("hub");
        import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        for (path, expected) in [
            (staging.clone(), 0o700),
            (unpacked.hub_db.clone(), 0o600),
            (hub.join(INCOMING_DB), 0o600),
        ] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, expected, "{}", path.display());
        }
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn a_backfill_sweep_after_the_round_trip_posts_no_reply() {
        let fx = fixture("dedupe", &[("lane-a", G1, "local")], false).await;
        let hub = fx.root.join("hub");
        import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        let pool = open_target(&hub).await;
        let cursor: String = sqlx::query_scalar(
            "SELECT last_ts FROM slack_cursors WHERE bot_id = 'B1' AND channel_id = 'C1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let wakes: i64 = sqlx::query_scalar(
            "SELECT last_seq FROM supervisor_event_cursors WHERE consumer = 'wakes'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wakes, 7);
        // The sweep replays every message the old machine answered. A reply goes out only for
        // a message past the cursor whose first-delivery insert wins (slack_turn's dedupe).
        let mut replies = 0;
        for ts in SEEN {
            if ts.parse::<f64>().unwrap() <= cursor.parse::<f64>().unwrap() {
                let first = sqlx::query(
                    "INSERT OR IGNORE INTO slack_inbound_seen(id, seen_at) VALUES(?, ?)",
                )
                .bind(format!("C1/{ts}"))
                .bind(NOW)
                .execute(&pool)
                .await
                .unwrap();
                replies += first.rows_affected();
            } else {
                replies += 1;
            }
        }
        assert_eq!(replies, 0);
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn an_archive_without_its_database_is_refused_and_nothing_is_staged() {
        let root = temp_root("no-db");
        let manifest = CheckpointManifest {
            format_version: CHECKPOINT_FORMAT_VERSION,
            schema_version: Some(crate::storage::latest_schema_version()),
            created_at: NOW.to_owned(),
            source_machine_id: "machine-a".to_owned(),
            supervisor_id: Some(SUP.to_owned()),
            memory_agent: SUPERVISOR_MEMORY_AGENT.to_owned(),
            memory: MemorySource::Absent,
            env_keys: Vec::new(),
            excluded_tables: Vec::new(),
            host_map: BTreeMap::new(),
            has_profile: false,
            provider: None,
        };
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let archive = root.join("checkpoint.tar.zst");
        fs::write(
            &archive,
            build_archive(&[(ARCHIVE_MANIFEST, manifest.as_slice())]).unwrap(),
        )
        .unwrap();
        let hub = root.join("hub");
        let error = import(
            &archive,
            &hub,
            "machine-a",
            &[],
            options(&root, &hub, 1_800_000_000),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "CHECKPOINT_MANIFEST_INVALID");
        assert!(!hub.join(INCOMING_DB).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A pre-change archive: its `manifest.json` has every field the old writer emitted and no
    /// `provider` key at all. It must still deserialize, which is exactly why the new field
    /// carries `#[serde(default)]` rather than being required.
    #[test]
    fn an_archive_manifest_written_before_the_provider_field_still_deserializes() {
        let old = serde_json::json!({
            "format_version": CHECKPOINT_FORMAT_VERSION,
            "created_at": NOW,
            "source_machine_id": "machine-a",
            "supervisor_id": SUP,
            "memory_agent": SUPERVISOR_MEMORY_AGENT,
            "memory": {"kind": "absent"},
            "env_keys": [],
            "excluded_tables": [],
            "host_map": {},
            "has_profile": false,
        });
        let manifest: CheckpointManifest =
            serde_json::from_slice(&serde_json::to_vec(&old).unwrap())
                .expect("an archive written before `provider` existed must still deserialize");
        assert_eq!(manifest.format_version, CHECKPOINT_FORMAT_VERSION);
        assert_eq!(manifest.provider, None, "an old archive names no provider");
        // And the gate does not turn an old archive into a refusal: no provider named, nothing
        // claimed, so only the daemon-side live check can speak for a real restore.
        assert!(crate::checkpoint::refuse_unless_manifest_rollback(&manifest).is_ok());
    }

    /// The restore gate: a checkpoint whose provider declared no conversation rollback is
    /// refused with a typed code, and the target tree is byte-identical afterwards: no staging
    /// directory, no staged database, nothing written.
    #[tokio::test]
    async fn a_checkpoint_whose_provider_cannot_roll_back_is_refused_before_anything_is_written() {
        let fx = fixture("provider-refused", &[("lane-a", G1, "local")], false).await;
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        let mut manifest: CheckpointManifest =
            serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        manifest.provider = Some(crate::checkpoint::ProviderCoordinates {
            id: "claude".to_owned(),
            rollback_conversation: false,
        });
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let mut entries: Vec<(&str, &[u8])> = vec![(ARCHIVE_MANIFEST, manifest.as_slice())];
        for (name, data) in &files {
            if name != ARCHIVE_MANIFEST {
                entries.push((name.as_str(), data.as_slice()));
            }
        }
        let archive = fx.root.join("provider-refused.tar.zst");
        fs::write(&archive, build_archive(&entries).unwrap()).unwrap();

        // The target does not exist yet. `import` creates the staging directory (and its
        // parents) as its very first filesystem action, so a gate that ran after that action
        // would leave `hub` behind. Its absence after the refusal is the ordering proof.
        let hub = fx.root.join("hub");
        assert!(!hub.exists(), "the target starts absent");

        let error = import(
            &archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap_err();

        assert_eq!(error.code(), CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED);
        assert!(
            error.to_string().contains("claude"),
            "the refusal names the provider"
        );
        assert!(
            !hub.exists(),
            "the gate ran before the staging directory was created"
        );
        assert!(!hub.join(INCOMING_DB).exists(), "nothing staged");
        assert!(
            !fs::read_dir(&fx.root).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".checkpoint-staging-")),
            "no staging directory was ever created"
        );
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// The end-to-end round trip T4 needs: a conversation exported by provider X produces a
    /// manifest carrying X, and importing that same archive into a machine whose build does not
    /// accept X is refused with nothing written. The archive comes from the real writer, so the
    /// refusal is reachable from a real checkpoint - not only from hand-edited bytes.
    #[tokio::test]
    async fn an_export_records_its_provider_and_an_archive_naming_another_provider_is_refused() {
        use crate::checkpoint::ProviderCoordinates;

        // Provider X writes the checkpoint.
        let fx = fixture_naming_provider(
            "provider-round-trip",
            &[("lane-a", G1, "local")],
            false,
            Some(ProviderCoordinates {
                id: "claude".to_owned(),
                rollback_conversation: false,
            }),
        )
        .await;

        // The produced archive's own manifest carries X: no hand-editing anywhere in this test.
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        let written: CheckpointManifest = serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        assert_eq!(
            written.provider.clone(),
            Some(ProviderCoordinates {
                id: "claude".to_owned(),
                rollback_conversation: false,
            }),
            "the exported manifest names the provider that owned the conversation"
        );
        assert_eq!(
            crate::checkpoint::peek_manifest(&fx.archive)
                .unwrap()
                .and_then(|m| m.provider),
            written.provider,
            "the reader sees the same provider the writer recorded"
        );

        // Restoring it is refused before anything is written, and `claude` is what it names.
        let hub = fx.root.join("hub");
        assert!(!hub.exists(), "the target starts absent");
        let error = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED);
        assert!(
            error.to_string().contains("claude"),
            "the refusal names the provider"
        );
        assert!(
            !hub.exists(),
            "the gate ran before the staging directory was created"
        );
        assert!(!hub.join(INCOMING_DB).exists(), "nothing staged");

        // And the other direction of the same fact: an archive of a provider that DID declare
        // rollback imports, so the refusal above is about the capability, not about name-matching.
        let permitting = fixture_naming_provider(
            "provider-permitted",
            &[("lane-a", G1, "local")],
            false,
            Some(ProviderCoordinates {
                id: "claude".to_owned(),
                rollback_conversation: true,
            }),
        )
        .await;
        let permitted_hub = permitting.root.join("hub");
        import(
            &permitting.archive,
            &permitted_hub,
            "machine-a",
            &[],
            options(&permitting.root, &permitted_hub, 1_800_000_000),
        )
        .await
        .expect("an archive whose provider declared rollback imports");
        assert!(
            permitted_hub.join(INCOMING_DB).exists(),
            "the permitted archive is staged"
        );

        fs::remove_dir_all(&fx.root).unwrap();
        fs::remove_dir_all(&permitting.root).unwrap();
    }

    /// Legacy archives really do exist with `"provider": null`, and they must keep importing:
    /// the field is additive, so no provider named means nothing claimed and nothing refused.
    #[tokio::test]
    async fn a_legacy_archive_with_a_null_provider_still_imports() {
        let fx =
            fixture_naming_provider("provider-null", &[("lane-a", G1, "local")], false, None).await;

        // The writer itself produced `null`, which is what every checkpoint before this change
        // carries.
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        let written: CheckpointManifest = serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        assert_eq!(
            written.provider, None,
            "a caller with no provider knowledge records none"
        );
        assert!(
            serde_json::from_slice::<serde_json::Value>(&files[ARCHIVE_MANIFEST])
                .unwrap()
                .get("provider")
                .is_some_and(serde_json::Value::is_null),
            "the archive really carries `provider: null`, not a missing key"
        );

        let hub = fx.root.join("hub");
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .expect("a legacy archive naming no provider still imports");
        assert_eq!(outcome.supervisor_id.as_deref(), Some(SUP));
        assert!(
            hub.join(INCOMING_DB).exists(),
            "the legacy archive is staged"
        );
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// A move's hand-off continues the holder's newest state, so the provider gate that refuses
    /// the same archive as a restore does not apply: it is staged.
    #[tokio::test]
    async fn a_handoff_stages_a_checkpoint_whose_provider_declared_no_rollback() {
        let fx = fixture_naming_provider(
            "provider-handoff",
            &[("lane-a", G1, "local")],
            false,
            Some(crate::checkpoint::ProviderCoordinates {
                id: "omo".to_owned(),
                rollback_conversation: false,
            }),
        )
        .await;
        let hub = fx.root.join("hub");
        let target = || options(&fx.root, &hub, 1_800_000_000);

        let refused = import(&fx.archive, &hub, "machine-a", &[], target())
            .await
            .unwrap_err();
        assert_eq!(refused.code(), CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED);

        let outcome = import_kind(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            target(),
            ImportKind::Handoff,
        )
        .await
        .expect("a hand-off imports without conversation rollback");
        assert_eq!(outcome.supervisor_id.as_deref(), Some(SUP));
        assert!(hub.join(INCOMING_DB).exists(), "the hand-off is staged");
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// The preflight refuses what the import would refuse (the provider gate for a restore, a
    /// target holding another supervisor), passes a hand-off, and writes nothing either way.
    #[tokio::test]
    async fn the_preflight_refuses_what_the_import_would_and_writes_nothing() {
        let fx = fixture_naming_provider(
            "preflight",
            &[("lane-a", G1, "local")],
            false,
            Some(crate::checkpoint::ProviderCoordinates {
                id: "omo".to_owned(),
                rollback_conversation: false,
            }),
        )
        .await;
        let fresh = fx.root.join("hub");

        let error = preflight(&fx.archive, &fresh, ImportKind::Restore)
            .await
            .unwrap_err();
        assert_eq!(error.code(), CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED);
        preflight(&fx.archive, &fresh, ImportKind::Handoff)
            .await
            .expect("a hand-off into a fresh hub passes");
        assert!(!fresh.exists(), "the preflight wrote nothing");

        let other = fx.root.join("hub-other");
        fs::create_dir_all(&other).unwrap();
        let pool = crate::storage::connect(&other.join(LIVE_DB)).await.unwrap();
        seed_identity(&pool, OTHER_SUP).await;
        crate::storage::close_fully(&pool).await;
        let error = preflight(&fx.archive, &other, ImportKind::Handoff)
            .await
            .unwrap_err();
        assert_eq!(error.code(), SUPERVISOR_IDENTITY_MISMATCH);
        assert!(!other.join(INCOMING_DB).exists(), "nothing staged");

        let empty = fx.root.join("empty.tar.zst");
        fs::write(&empty, build_archive(&[]).unwrap()).unwrap();
        let error = preflight(&empty, &fresh, ImportKind::Handoff)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "CHECKPOINT_MANIFEST_INVALID");
        fs::remove_dir_all(&fx.root).unwrap();
    }

    #[tokio::test]
    async fn cross_machine_stage_clears_source_pane_conversation_guard_and_cwd() {
        let root = temp_root("pane-session-move");
        let src = root.join("src.sqlite");
        let dst_other = root.join("other.sqlite");
        let dst_same = root.join("same.sqlite");
        let pool = crate::storage::connect(&src).await.unwrap();
        sqlx::query(
            "INSERT INTO supervisor_pane_sessions
                (session, kind, title, agent, wanted_agent, cwd, pane, conversation,
                 launch_request, guard, state)
             VALUES ('default', 'owner', 'Supervisor', 'maho', 'maho', '/source/home',
                     'pane-from-a', 'conv-from-a', 'launch-from-a', 'guard-from-a', 'live')",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::storage::close_fully(&pool).await;
        crate::storage::seal(&src).await.unwrap();

        stage_database(
            &src,
            &dst_other,
            "machine-b",
            "machine-a",
            &[],
            1_800_000_000,
        )
        .await
        .unwrap();
        let other_pool = open_staged(&dst_other).await.unwrap();
        let row: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = sqlx::query_as(
            "SELECT pane, conversation, launch_request, guard, cwd, state
                   FROM supervisor_pane_sessions WHERE session = 'default'",
        )
        .fetch_one(&other_pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("pane-from-a"));
        assert_eq!(row.1, None);
        assert_eq!(row.2, None);
        assert_eq!(row.3, None);
        assert_eq!(row.4, "");
        assert_eq!(row.5, "live");
        crate::storage::close_fully(&other_pool).await;

        stage_database(
            &src,
            &dst_same,
            "machine-a",
            "machine-a",
            &[],
            1_800_000_000,
        )
        .await
        .unwrap();
        let same_pool = open_staged(&dst_same).await.unwrap();
        let row: (Option<String>, String) = sqlx::query_as(
            "SELECT conversation, cwd FROM supervisor_pane_sessions WHERE session = 'default'",
        )
        .fetch_one(&same_pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("conv-from-a"));
        assert_eq!(row.1, "/source/home");
        crate::storage::close_fully(&same_pool).await;

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_version_2_round_trip_records_format_and_schema_version() {
        let fx = fixture("v2-round-trip", &[("lane-a", G1, "local")], false).await;
        let manifest = crate::checkpoint::peek_manifest(&fx.archive)
            .unwrap()
            .expect("v2 archive carries a manifest");
        assert_eq!(manifest.format_version, 2);
        assert_eq!(
            manifest.schema_version,
            Some(crate::storage::latest_schema_version())
        );

        let hub = fx.root.join("hub");
        let outcome = import(
            &fx.archive,
            &hub,
            "machine-a",
            &[],
            options(&fx.root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        assert_eq!(outcome.supervisor_id.as_deref(), Some(SUP));
        let pool = open_target(&hub).await;
        assert_eq!(
            hub_rows(&pool).await,
            (vec![SUP.to_owned()], vec![G1.to_owned()])
        );
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&fx.root).unwrap();
    }

    /// The goal of the old hub that had already finished.
    const G4: &str = "dddddddd-0000-4000-8000-000000000004";

    /// Machine-a's hub as a build without the work core leaves it: a ready goal, one its owner
    /// paused, one waiting for the owner and a finished one.
    async fn old_source_hub(dir: &Path) -> SqlitePool {
        let pool = ferryx_hub_work::testkit::old_database(&dir.join(LIVE_DB))
            .await
            .unwrap();
        seed_identity(&pool, SUP).await;
        exec(
            &pool,
            "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
             VALUES(?, ?, 'ferryx', 'github.com/o/ferryx', ?)",
            &[PROJECT, SUP, NOW],
        )
        .await;
        // (lane, lane status, goal, run state, held from, whether its instruction was sent)
        for (lane, status, goal, run_state, held_from, sent) in [
            ("lane-a", "working", G1, "ready", "", false),
            ("lane-b", "working", G2, "paused", "ready", false),
            ("lane-c", "working", G3, "awaiting_owner", "", true),
            ("lane-d", "verified_done", G4, "completed", "", true),
        ] {
            // A settled attempt names its run, its session and when it was claimed.
            let (state, run_id, session, claimed_at) = if sent {
                ("settled", "old-run", "old-session", NOW)
            } else {
                ("ready", "", "", "")
            };
            let request = ferryx_hub_core::supervisor::dispatch_request_id(goal, 1, 1);
            exec(
                &pool,
                "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                     last_activity_at, host_id)
                 VALUES(?, 'Lane', 'lead', '/tmp', 'lead', ?, 'file a', ?, 'local')",
                &[lane, status, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO lane_goal(lane_key, updated_at) VALUES(?, ?)",
                &[lane, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                     owner_principal, run_state, held_from, created_at, updated_at)
                 VALUES(?, ?, ?, ?, 'owner:u1', ?, nullif(?, ''), ?, ?)",
                &[goal, SUP, PROJECT, lane, run_state, held_from, NOW, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_execution_bindings(goal_id, kind, host_id, updated_at)
                 VALUES(?, 'pty', 'local', ?)",
                &[goal, NOW],
            )
            .await;
            exec(
                &pool,
                "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id,
                     generation, instruction, state, run_id, provider_session_id, claimed_at,
                     created_at, updated_at)
                 VALUES(?, 1, 1, ?, 1, 'continue', ?, nullif(?, ''), nullif(?, ''), nullif(?, ''),
                     ?, ?)",
                &[goal, &request, state, run_id, session, claimed_at, NOW, NOW],
            )
            .await;
        }
        pool
    }

    /// The archive the build before the work core wrote of `pool`: its database is copied by the
    /// same steps as now, and its manifest is format 1 with no `schema_version`.
    async fn format_1_archive(root: &Path, pool: &SqlitePool) -> PathBuf {
        let current = root.join("current.tar.zst");
        let request = ExportRequest::new(
            root.join("source"),
            "machine-a".to_owned(),
            current.clone(),
            default_private_writer(),
        );
        export(pool, &request).await.unwrap();
        let mut files = read_archive(&fs::read(&current).unwrap()).unwrap();
        let mut manifest: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        manifest.insert("format_version".to_owned(), serde_json::json!(1));
        manifest.remove("schema_version");
        files.insert(
            ARCHIVE_MANIFEST.to_owned(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        );
        let entries: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, data)| (name.as_str(), data.as_slice()))
            .collect();
        let archive = root.join("format-1.tar.zst");
        fs::write(&archive, build_archive(&entries).unwrap()).unwrap();
        archive
    }

    /// A goal's phase, run state and the kinds of its open blocks.
    async fn converted(pool: &SqlitePool, goal: &str) -> (String, String, Vec<String>) {
        let (phase, run_state) =
            sqlx::query_as("SELECT phase, run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(goal)
                .fetch_one(pool)
                .await
                .unwrap();
        let blocks = sqlx::query_scalar(
            "SELECT kind FROM work_blocks WHERE goal_id = ? AND closed_at_ms IS NULL",
        )
        .bind(goal)
        .fetch_all(pool)
        .await
        .unwrap();
        (phase, run_state, blocks)
    }

    fn goal_is(phase: &str, run_state: &str, blocks: &[&str]) -> (String, String, Vec<String>) {
        let blocks = blocks.iter().map(|kind| (*kind).to_owned()).collect();
        (phase.to_owned(), run_state.to_owned(), blocks)
    }

    #[tokio::test]
    async fn an_archive_from_before_the_work_core_is_converted_and_its_goals_continue() {
        let root = temp_root("pre-work-core");
        fs::create_dir_all(root.join("source")).unwrap();
        let old = old_source_hub(&root.join("source")).await;
        let archive = format_1_archive(&root, &old).await;
        crate::storage::close_fully(&old).await;

        let hub = root.join("hub");
        preflight(&archive, &hub, ImportKind::Restore)
            .await
            .unwrap();
        let outcome = import(
            &archive,
            &hub,
            "machine-a",
            &[],
            options(&root, &hub, 1_800_000_000),
        )
        .await
        .unwrap();
        assert_eq!(outcome.supervisor_id.as_deref(), Some(SUP));
        assert!(outcome.unmapped_hosts.is_empty());
        let pool = open_target(&hub).await;

        assert_eq!(converted(&pool, G1).await, goal_is("queued", "ready", &[]));
        assert_eq!(
            converted(&pool, G2).await,
            goal_is("queued", "paused", &["owner_pause"])
        );
        assert_eq!(
            converted(&pool, G3).await,
            goal_is("checking", "awaiting_owner", &["owner_decision"])
        );
        assert_eq!(
            converted(&pool, G4).await,
            goal_is("done", "completed", &[])
        );

        let revocations = Revocations::default();
        let context = Context {
            revocations: &revocations,
            now_ms: 1_800_000_100_000,
            delivery: None,
        };
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM supervisor_goals WHERE goal_id = ?")
                .bind(G2)
                .fetch_one(&pool)
                .await
                .unwrap();
        let resume = WorkCommand::Resume {
            revision: u64::try_from(revision).unwrap(),
        };
        apply(&pool, &context, G2, resume).await.unwrap();
        assert_eq!(converted(&pool, G2).await, goal_is("queued", "ready", &[]));
        for (goal, run_id) in [(G1, "run-a"), (G2, "run-b")] {
            let claim = WorkCommand::Claim {
                run_id: run_id.to_owned(),
                harness_id: "harness".to_owned(),
                account_id: "account".to_owned(),
            };
            apply(&pool, &context, goal, claim).await.unwrap();
            assert_eq!(
                converted(&pool, goal).await,
                goal_is("sending", "dispatching", &[])
            );
        }
        crate::storage::close_fully(&pool).await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_checkpoint_with_a_newer_schema_version_is_refused_before_anything_is_written() {
        let fx = fixture("too-new", &[("lane-a", G1, "local")], false).await;
        let files = read_archive(&fs::read(&fx.archive).unwrap()).unwrap();
        let mut manifest: CheckpointManifest =
            serde_json::from_slice(&files[ARCHIVE_MANIFEST]).unwrap();
        manifest.schema_version = Some(crate::storage::latest_schema_version() + 1);
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let mut entries: Vec<(&str, &[u8])> = vec![(ARCHIVE_MANIFEST, manifest_bytes.as_slice())];
        for (name, data) in &files {
            if name != ARCHIVE_MANIFEST {
                entries.push((name.as_str(), data.as_slice()));
            }
        }
        let newer_archive = fx.root.join("newer.tar.zst");
        fs::write(&newer_archive, build_archive(&entries).unwrap()).unwrap();

        let hub = fx.root.join("hub");
        for kind in [ImportKind::Restore, ImportKind::Handoff] {
            let err = preflight(&newer_archive, &hub, kind).await.unwrap_err();
            assert_eq!(err.code(), CHECKPOINT_TOO_NEW);
            let err = import_kind(
                &newer_archive,
                &hub,
                "machine-a",
                &[],
                options(&fx.root, &hub, 1_800_000_000),
                kind,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), CHECKPOINT_TOO_NEW);
            assert!(!hub.exists(), "refused before creating hub dir");
            assert!(!hub.join(INCOMING_DB).exists(), "no .incoming written");
        }
        fs::remove_dir_all(&fx.root).unwrap();
    }
}
