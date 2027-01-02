//! Bounded checkpoint archive reader/writer, private file helpers, and lightweight archive
//! metadata shared between `hub_env`, `cron_pin`, `supervisor`, and `ferryx-hub-checkpoint`.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::error::Result;

/// Maximum compressed checkpoint size.
pub const CHECKPOINT_MAX_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound for a decompressed checkpoint, so a small archive cannot expand without limit.
pub const CHECKPOINT_MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// Upper bound for one archive entry held in memory (manifest, env, profile).
pub const CHECKPOINT_MAX_BUFFERED_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
/// Error code surfaced in status when the archive exceeds the budget.
pub const CHECKPOINT_TOO_LARGE: &str = "CHECKPOINT_TOO_LARGE";
/// Import refused: the checkpoint's database schema is newer than this build's newest migration.
pub const CHECKPOINT_TOO_NEW: &str = "CHECKPOINT_TOO_NEW";
/// Manifest format version.
pub const CHECKPOINT_FORMAT_VERSION: u32 = 2;

pub const ARCHIVE_MANIFEST: &str = "manifest.json";
pub const ARCHIVE_DATABASE: &str = "hub.sqlite";
pub const ARCHIVE_ENV: &str = "env/hub.env";
pub const ARCHIVE_PROFILE: &str = "profile/omo.jsonc";
pub const ARCHIVE_MEMORY_BUNDLE: &str = "memory/supervisor.bundle";

pub const HOST_ID_TABLES: &[&str] = &[
    "supervisor_project_hosts",
    "supervisor_execution_bindings",
    "supervisor_dispatches",
    "lanes",
    "fleet_inventory_cache",
];
pub const UNMAPPED_HOST_PREFIX: &str = "unmapped:";

pub const ARCHIVED_SOURCE_PREFIX: &str = "archived:";

const ZSTD_LEVEL: i32 = 3;

/// Writes `bytes` to `path` creating the file owner-only (0600 / private ACL).
pub type PrivateFileWriter = Arc<dyn Fn(&Path, &[u8]) -> io::Result<()> + Send + Sync>;

/// The provider conversation a checkpoint's filesystem state belongs to (diagnostics only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCoordinates {
    pub id: String,
    #[serde(default)]
    pub rollback_conversation: bool,
}

/// Where the supervisor memory comes from on import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemorySource {
    Absent,
    Bundle { agent_dir: String },
    Remote { remote: String },
}

/// `manifest.json` of a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointManifest {
    pub format_version: u32,
    #[serde(default)]
    pub schema_version: Option<i64>,
    pub created_at: String,
    pub source_machine_id: String,
    pub supervisor_id: Option<String>,
    pub memory_agent: String,
    pub memory: MemorySource,
    pub env_keys: Vec<String>,
    pub excluded_tables: Vec<String>,
    pub host_map: BTreeMap<String, String>,
    pub has_profile: bool,
    #[serde(default)]
    pub provider: Option<ProviderCoordinates>,
}

/// Export / archive failure.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    #[error("CHECKPOINT_TOO_LARGE: checkpoint is {bytes} bytes, budget {budget}")]
    TooLarge { bytes: u64, budget: u64 },
    #[error("checkpoint io: {0}")]
    Io(#[from] io::Error),
    #[error("checkpoint sqlite: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("checkpoint integrity_check: {0}")]
    Integrity(String),
    #[error("checkpoint: {0}")]
    Other(String),
}

impl CheckpointError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => CHECKPOINT_TOO_LARGE,
            Self::Io(_) => "CHECKPOINT_IO",
            Self::Sql(_) => "CHECKPOINT_SQL",
            Self::Integrity(_) => "CHECKPOINT_INTEGRITY",
            Self::Other(_) => "CHECKPOINT_FAILED",
        }
    }
}

pub fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Creates the new directory `path` (and its missing parents), mode 0700 on unix. Blocking.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    builder.create(path)
}

/// Creates `path` (never overwriting) with mode 0600 on unix and writes `bytes`.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = create_private(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn default_private_writer() -> PrivateFileWriter {
    Arc::new(write_private_file)
}

pub fn build_archive(entries: &[(&str, &[u8])]) -> std::result::Result<Vec<u8>, CheckpointError> {
    let encoder = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
    let mut builder = tar::Builder::new(encoder);
    for (name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(0);
        builder.append_data(&mut header, name, *data)?;
    }
    Ok(builder.into_inner()?.finish()?)
}

pub fn read_archive(
    bytes: &[u8],
) -> std::result::Result<BTreeMap<String, Vec<u8>>, CheckpointError> {
    let mut files = BTreeMap::new();
    visit_archive(bytes, CHECKPOINT_MAX_ARCHIVE_BYTES, |name, entry| {
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        files.insert(name.to_owned(), data);
        Ok(())
    })?;
    Ok(files)
}

pub fn visit_archive(
    bytes: &[u8],
    limit: u64,
    mut visit: impl FnMut(&str, &mut dyn Read) -> std::result::Result<(), CheckpointError>,
) -> std::result::Result<(), CheckpointError> {
    visit_archive_reader(bytes, limit, |name, entry| {
        visit(name, entry)?;
        Ok(ControlFlow::Continue(()))
    })
}

/// Streams a zstd-compressed tar archive from `reader` with a decompressed byte bound of `limit`.
/// Returning `ControlFlow::Break(())` from `visit` stops reading immediately without decompressing
/// the remaining entries.
pub fn visit_archive_reader<R: Read>(
    reader: R,
    limit: u64,
    mut visit: impl FnMut(&str, &mut dyn Read) -> std::result::Result<ControlFlow<()>, CheckpointError>,
) -> std::result::Result<(), CheckpointError> {
    let exceeded = Rc::new(Cell::new(false));
    let result = visit_entries_reader(reader, limit, &exceeded, &mut visit);
    if exceeded.get() {
        return Err(CheckpointError::TooLarge {
            bytes: limit.saturating_add(1),
            budget: limit,
        });
    }
    result
}

fn visit_entries_reader<R: Read>(
    reader: R,
    limit: u64,
    exceeded: &Rc<Cell<bool>>,
    visit: &mut dyn FnMut(
        &str,
        &mut dyn Read,
    ) -> std::result::Result<ControlFlow<()>, CheckpointError>,
) -> std::result::Result<(), CheckpointError> {
    let decoder = zstd::stream::read::Decoder::new(reader)?;
    let mut archive = tar::Archive::new(BoundedReader {
        inner: decoder,
        left: limit,
        exceeded: Rc::clone(exceeded),
    });
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        if visit(&name, &mut entry)?.is_break() {
            break;
        }
    }
    Ok(())
}

struct BoundedReader<R> {
    inner: R,
    left: u64,
    exceeded: Rc<Cell<bool>>,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.left.checked_sub(n as u64) {
            Some(left) => {
                self.left = left;
                Ok(n)
            }
            None => {
                self.exceeded.set(true);
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed checkpoint exceeds its bound",
                ))
            }
        }
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes.as_ref())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

pub fn stream_private(
    entry: &mut dyn Read,
    path: &Path,
) -> std::result::Result<(), CheckpointError> {
    let mut file = create_private(path)?;
    io::copy(entry, &mut file)?;
    file.sync_all()?;
    Ok(())
}

pub fn read_buffered(entry: &mut dyn Read) -> std::result::Result<Vec<u8>, CheckpointError> {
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

/// Streams only the hub database of the checkpoint `archive` to `dest` (owner-only) and
/// returns its manifest. Blocking.
pub fn extract_database_raw(archive: &Path, dest: &Path) -> io::Result<CheckpointManifest> {
    let bytes = fs::metadata(archive)?.len();
    if bytes > CHECKPOINT_MAX_COMPRESSED_BYTES {
        return Err(io::Error::other(
            CheckpointError::TooLarge {
                bytes,
                budget: CHECKPOINT_MAX_COMPRESSED_BYTES,
            }
            .to_string(),
        ));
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
    })
    .map_err(|error| io::Error::other(error.to_string()))?;
    let manifest =
        manifest.ok_or_else(|| io::Error::other(format!("missing {ARCHIVE_MANIFEST}")))?;
    let manifest: CheckpointManifest =
        serde_json::from_slice(&manifest).map_err(|error| io::Error::other(error.to_string()))?;
    if !matches!(manifest.format_version, 1 | CHECKPOINT_FORMAT_VERSION) {
        return Err(io::Error::other(format!(
            "unsupported format_version {}",
            manifest.format_version
        )));
    }
    let supported = crate::storage::latest_schema_version();
    if let Some(incoming) = manifest.schema_version {
        if incoming > supported {
            return Err(io::Error::other(format!(
                "{CHECKPOINT_TOO_NEW}: checkpoint schema_version {incoming} is newer than this build's {supported}"
            )));
        }
    }
    if manifest
        .supervisor_id
        .as_ref()
        .is_some_and(|id| id.len() != 36)
    {
        return Err(io::Error::other("supervisor_id is not a uuid"));
    }
    if !safe_name(&manifest.memory_agent) {
        return Err(io::Error::other(format!(
            "unsafe memory agent {:?}",
            manifest.memory_agent
        )));
    }
    if !has_db {
        return Err(io::Error::other(format!("missing {ARCHIVE_DATABASE}")));
    }
    Ok(manifest)
}

/// `(supervisor_id, goal_id)` of an archived adoption's source id, `None` for any other id.
pub fn parse_archived_source(source_id: &str) -> Option<(String, String)> {
    let rest = source_id.strip_prefix(ARCHIVED_SOURCE_PREFIX)?;
    let (supervisor_id, goal_id) = rest.split_once(':')?;
    if supervisor_id.is_empty() || goal_id.is_empty() || goal_id.contains(':') {
        return None;
    }
    Some((supervisor_id.to_owned(), goal_id.to_owned()))
}

/// The imported Slack home channel from `hub_meta` or `SLACK_HOME_CHANNEL`.
pub async fn imported_slack_home(pool: &SqlitePool) -> Result<Option<String>> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'slack_home_channel'")
            .fetch_optional(pool)
            .await?;
    Ok(value
        .and_then(|value| crate::text_guard::normalize_slack_home(&value))
        .or_else(|| {
            crate::hub_env::var("SLACK_HOME_CHANNEL")
                .ok()
                .and_then(|value| crate::text_guard::normalize_slack_home(&value))
        }))
}
