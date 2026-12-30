//! Installs the Chromium engine on demand, so Ferryx ships without it and users who never
//! open a Chromium tab never download it.
//!
//! The engine is published as one zip per platform with a manifest beside it, and the manifest
//! carries a detached ed25519 signature (`manifest.json.sig`, base64 of the 64 signature bytes)
//! made with a key whose public half is compiled in here. Installing:
//!
//! 1. downloads the manifest and its signature and refuses an unsigned or wrongly signed one;
//! 2. streams this platform's zip into `<root>/.download-*.part`, checking size and SHA-256
//!    against the signed manifest (a short, cut off, oversized or changed download is refused
//!    and its part file removed);
//! 3. unpacks it into `<root>/.staging-*` and renames that to `<root>/<version>_<sha12>`;
//!    a version dir is complete only with its `.ferryx-complete` marker, written last;
//!    symlinks are restored (Unix only) when they point inside the engine dir;
//! 4. points `<root>/active` at the new directory (written to a temp file and renamed over the
//!    old pointer, so a crash leaves either the old or the new engine active, never neither),
//!    remembers the one it replaced in `<root>/previous` for rollback, and removes older ones.
//!
//! `<root>` is `<data>/browser-engine`. An install made before the pointer existed
//! (`<root>/<version>`) is still found.

use ed25519_dalek::{Signature, VerifyingKey};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

/// The engine version this build drives. The engine's switches and window handling change with
/// the Ferryx side, so the app only installs the build made for it.
pub const ENGINE_VERSION: &str = "156.2.0-ferryx.3";

/// Engine versions this build can run: the one it installs first, then older builds that speak
/// the same protocol and may stay active through a rollback.
pub const SUPPORTED_ENGINE_VERSIONS: &[&str] =
    &[ENGINE_VERSION, "156.2.0-ferryx.2", "156.2.0-ferryx.1"];

/// Where the per-version manifest is published.
pub const MANIFEST_URL: &str =
    "https://github.com/Indosaram/ferryx/releases/download/browser-engine-156.2.0-ferryx.3/manifest.json";

/// Public keys (base64 of the 32 key bytes) whose manifest signatures this build accepts.
/// `scripts/browser-engine/release-engine.mjs keygen` prints the line to add here; the private
/// key never enters the repository. Keep the previous key listed for one release when rotating.
///
/// - The release key (2026-12-18), which signs `156.2.0-ferryx.3` on: private half at
///   `~/.config/ferryx/engine-key/engine-manifest.key` on the owner's Mac; SHA-256 of the 32 raw
///   public key bytes `ac996e2a089a5d6fd26dec3334c17fb6f28e4f4379c33187c40591e62e2721df`.
/// - The previous release key (2026-11-02), which signed the published `ferryx.1` and `ferryx.2`
///   manifests; its private half is lost, so it signs nothing new. SHA-256 of its public key
///   bytes `0ea02f0520f6f2554d110ad9e5c236919642b62fbb034280a6578f0b95f2465c`.
pub const TRUSTED_MANIFEST_KEYS: &[&str] = &[
    "jz0m4medX7T8ZT1GUl9Un/jZDhvuRkPogbHeeV4m56M=",
    "E4hDSjwJ9pydchacNAataX+j2/nWHaZ3csiXV7VrTKs=",
];

/// A debug build may trust one more key from this variable, so QA can install an engine signed
/// with a throwaway key. Release builds ignore it.
pub const DEBUG_PUBLIC_KEY_ENV: &str = "FERRYX_BROWSER_ENGINE_PUBLIC_KEY";

const ACTIVE_POINTER: &str = "active";
const PREVIOUS_POINTER: &str = "previous";
/// Written last into an unpacked engine dir; a dir without it is damaged and unpacked again.
const COMPLETE_MARKER: &str = ".ferryx-complete";
/// Written beside (not inside) the engine root when the user removes the engine, so the removal
/// survives a restart: while it exists a run does not reinstall the bundled engine on its own
/// ([`auto_install_bundled`]). Any install clears it.
const REMOVED_MARKER: &str = "browser-engine-removed";

/// How long the engine download waits to connect.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the engine download waits for the next bytes before giving up on a stalled server.
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The client for engine downloads. Per-read rather than whole-request timeouts, so a slow but
/// moving download finishes while a stalled one fails instead of keeping the install busy.
pub fn http_client(connect: Duration, read: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Ferryx/", env!("FERRYX_APP_VERSION")))
        .connect_timeout(connect)
        .read_timeout(read)
        .build()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub version: String,
    pub platforms: HashMap<String, Artifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    rename_all = "camelCase",
    tag = "state",
    rename_all_fields = "camelCase"
)]
pub enum EngineStatus {
    /// No engine for this platform.
    Unsupported,
    NotInstalled,
    /// `previous` is the version a rollback returns to, when one is kept and runnable.
    Installed {
        version: String,
        previous: Option<String>,
        /// Set when the installed engine cannot run in this session, e.g. `"wayland-session"`
        /// (a native Wayland window cannot host it); tabs then stay on the system webview.
        #[serde(skip_serializing_if = "Option::is_none")]
        inactive: Option<String>,
        /// Why, more precisely, when known: on Linux the typed reason a native Wayland
        /// window cannot show off-screen Chromium tabs (`OffscreenUnavailable::token`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inactive_detail: Option<String>,
    },
}

/// Why an installed engine cannot run in this session: a token the UI branches on, and an
/// optional finer cause for logs and Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inactive {
    pub reason: &'static str,
    pub detail: Option<&'static str>,
}

impl Inactive {
    pub const fn new(reason: &'static str) -> Self {
        Self {
            reason,
            detail: None,
        }
    }
}

/// Why an install, rollback or removal failed. Serialized (tag `reason`) into the IPC error's
/// `details`, so the settings page names the cause instead of parsing the message.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq, Serialize)]
#[serde(
    rename_all = "camelCase",
    tag = "reason",
    rename_all_fields = "camelCase"
)]
pub enum InstallError {
    #[error("no engine is published for {platform}")]
    Unsupported { platform: String },
    #[error("engine manifest is for {found}, this build needs {expected}")]
    VersionMismatch { expected: String, found: String },
    #[error("the engine manifest is not signed")]
    Unsigned,
    #[error("the engine manifest signature is not valid for this build")]
    BadSignature,
    #[error("engine manifest is invalid: {detail}")]
    BadManifest { detail: String },
    #[error("engine download stopped after {received} of {expected} bytes")]
    Partial { expected: u64, received: u64 },
    #[error("engine download is larger than the {expected} bytes the manifest says")]
    Oversized { expected: u64 },
    #[error("engine download does not match its checksum")]
    ChecksumMismatch,
    #[error("not enough disk space for the engine: {detail}")]
    DiskFull { detail: String },
    #[error("engine archive is invalid: {detail}")]
    BadArchive { detail: String },
    #[error("engine archive has no {executable}")]
    MissingExecutable { executable: String },
    #[error("an engine install is already running")]
    Busy,
    #[error("no earlier engine is kept to roll back to")]
    NoRollback,
    #[error("{detail}")]
    Io { detail: String },
    #[error("engine download failed: {detail}")]
    Network { detail: String },
}

impl From<std::io::Error> for InstallError {
    fn from(error: std::io::Error) -> Self {
        if is_disk_full(&error) {
            Self::DiskFull {
                detail: error.to_string(),
            }
        } else {
            Self::Io {
                detail: error.to_string(),
            }
        }
    }
}

/// Whether an I/O error means the volume is full: `StorageFull`, or the raw OS codes for it
/// where std does not map them (ENOSPC/EDQUOT, ERROR_DISK_FULL/ERROR_HANDLE_DISK_FULL).
pub fn is_disk_full(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    ) {
        return true;
    }
    match error.raw_os_error() {
        #[cfg(unix)]
        Some(code) => code == libc::ENOSPC || code == libc::EDQUOT,
        #[cfg(windows)]
        Some(code) => code == 39 || code == 112,
        _ => false,
    }
}

/// The manifest key for the running platform, or `None` where no engine is built.
pub fn platform_key() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("windows-x86_64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        _ => None,
    }
}

pub fn engine_root(data_dir: &Path) -> PathBuf {
    data_dir.join("browser-engine")
}

/// The directory of the active engine: the one `active` names, else an install made before
/// the pointer existed. A pointer to a version this build cannot run counts as none.
pub fn active_dir(data_dir: &Path) -> Option<PathBuf> {
    let root = engine_root(data_dir);
    match read_pointer(&root, ACTIVE_POINTER) {
        Some(name) => is_supported_dir(&name).then(|| root.join(name)),
        None => {
            let legacy = root.join(ENGINE_VERSION);
            legacy.is_dir().then_some(legacy)
        }
    }
}

/// Where the engine runs from: the active install, else where a pre-pointer install lived.
pub fn install_dir(data_dir: &Path) -> PathBuf {
    active_dir(data_dir).unwrap_or_else(|| engine_root(data_dir).join(ENGINE_VERSION))
}

pub fn status(data_dir: &Path, executable: &str) -> EngineStatus {
    if platform_key().is_none() {
        return EngineStatus::Unsupported;
    }
    let Some(active) = active_dir(data_dir).filter(|dir| dir.join(executable).is_file()) else {
        return EngineStatus::NotInstalled;
    };
    EngineStatus::Installed {
        version: dir_version(&active),
        previous: rollback_target(data_dir, executable).map(|dir| dir_version(&dir)),
        inactive: None,
        inactive_detail: None,
    }
}

/// Marks an installed engine that this session cannot run (`inactive.reason`, e.g.
/// `"wayland-session"`).
pub fn mark_inactive(status: EngineStatus, inactive: Option<Inactive>) -> EngineStatus {
    match (status, inactive) {
        (
            EngineStatus::Installed {
                version, previous, ..
            },
            Some(inactive),
        ) => EngineStatus::Installed {
            version,
            previous,
            inactive: Some(inactive.reason.to_string()),
            inactive_detail: inactive.detail.map(str::to_string),
        },
        (status, _) => status,
    }
}

/// The engine version in `dir`'s name (`156.2.0-ferryx.2_0123456789ab` -> `156.2.0-ferryx.2`).
pub fn dir_version(dir: &Path) -> String {
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    version_of(&name).to_string()
}

/// The first engine version that paints tabs off screen, on every OS. The published
/// `156.2.0-ferryx.2` archives predate `engine/osr.rs` on all three platforms: their Linux
/// `ferryx_engine` holds no `ferryx-osr` switch nor `osr-buffer`/`osr-frame` lines, so it
/// ignores `--ferryx-osr`, opens an X11 window (and exits without an X server), and never
/// paints a frame Ferryx could read.
pub const FIRST_OFFSCREEN_VERSION: &str = "156.2.0-ferryx.3";

/// Whether engine `version` paints its tabs off screen. A dev engine (no version in its
/// directory name) is taken to be current.
pub fn version_supports_offscreen(version: &str) -> bool {
    !["156.2.0-ferryx.1", "156.2.0-ferryx.2"].contains(&version)
}

/// Whether the engine in `engine_dir` can paint its tabs off screen (a native Wayland session,
/// or a headless engine on any OS).
pub fn supports_offscreen(engine_dir: &Path) -> bool {
    version_supports_offscreen(&dir_version(engine_dir))
}

/// `156.2.0-ferryx.1_0123456789ab` -> `156.2.0-ferryx.1`; a pre-pointer dir is just the version.
fn version_of(dir_name: &str) -> &str {
    dir_name
        .rsplit_once('_')
        .map_or(dir_name, |(version, _)| version)
}

fn is_supported_dir(name: &str) -> bool {
    is_single_component(name) && SUPPORTED_ENGINE_VERSIONS.contains(&version_of(name))
}

fn is_single_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn read_pointer(root: &Path, pointer: &str) -> Option<String> {
    let name = std::fs::read_to_string(root.join(pointer)).ok()?;
    let name = name.trim();
    is_single_component(name).then(|| name.to_string())
}

/// Replaces a pointer file in one rename, so readers see the old or the new name. The temp file
/// is synced before the rename, so a crash cannot leave the pointer empty.
fn write_pointer(root: &Path, pointer: &str, name: &str) -> Result<(), InstallError> {
    use std::io::Write;
    let temp = root.join(format!(".{pointer}-{}", uuid::Uuid::new_v4()));
    let result = std::fs::File::create(&temp)
        .and_then(|mut file| {
            file.write_all(name.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, root.join(pointer)));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(root).and_then(|dir| dir.sync_all()) {
        tracing::warn!(root = %root.display(), "could not sync the engine dir: {error}");
    }
    Ok(())
}

/// Picks this platform's artifact from a manifest made for this build.
pub fn select_artifact(manifest: &Manifest, platform: &str) -> Result<Artifact, InstallError> {
    if manifest.version != ENGINE_VERSION {
        return Err(InstallError::VersionMismatch {
            expected: ENGINE_VERSION.to_string(),
            found: manifest.version.clone(),
        });
    }
    manifest
        .platforms
        .get(platform)
        .cloned()
        .ok_or_else(|| InstallError::Unsupported {
            platform: platform.to_string(),
        })
}

/// The keys this build trusts: the compiled-in list, plus the debug-only override.
pub fn trusted_keys() -> Vec<VerifyingKey> {
    let mut keys: Vec<VerifyingKey> = TRUSTED_MANIFEST_KEYS
        .iter()
        .filter_map(|key| parse_public_key(key))
        .collect();
    if cfg!(debug_assertions) {
        if let Some(key) = std::env::var(DEBUG_PUBLIC_KEY_ENV)
            .ok()
            .and_then(|key| parse_public_key(&key))
        {
            keys.push(key);
        }
    }
    keys
}

/// A base64 (standard alphabet) ed25519 public key.
pub fn parse_public_key(encoded: &str) -> Option<VerifyingKey> {
    use base64::Engine as _;
    let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?
        .try_into()
        .ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

/// Checks the manifest's detached signature against `keys` and parses it. The signature covers
/// the manifest bytes exactly as served.
pub fn verify_manifest(
    manifest: &[u8],
    signature: &str,
    keys: &[VerifyingKey],
) -> Result<Manifest, InstallError> {
    use base64::Engine as _;
    let signature = signature.trim();
    if signature.is_empty() {
        return Err(InstallError::Unsigned);
    }
    let signature = base64::engine::general_purpose::STANDARD
        .decode(signature)
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
        .ok_or(InstallError::BadSignature)?;
    if !keys
        .iter()
        .any(|key| key.verify_strict(manifest, &signature).is_ok())
    {
        return Err(InstallError::BadSignature);
    }
    serde_json::from_slice(manifest).map_err(|error| InstallError::BadManifest {
        detail: error.to_string(),
    })
}

/// Checks a download as it arrives: never more bytes than the manifest says, and on `finish`
/// exactly that many with the manifest's SHA-256.
pub struct DownloadCheck {
    hasher: Sha256,
    received: u64,
    expected_size: u64,
    expected_sha256: String,
}

impl DownloadCheck {
    pub fn new(artifact: &Artifact) -> Self {
        Self {
            hasher: Sha256::new(),
            received: 0,
            expected_size: artifact.size,
            expected_sha256: artifact.sha256.trim().to_ascii_lowercase(),
        }
    }

    pub fn update(&mut self, chunk: &[u8]) -> Result<(), InstallError> {
        self.received += chunk.len() as u64;
        if self.received > self.expected_size {
            return Err(InstallError::Oversized {
                expected: self.expected_size,
            });
        }
        self.hasher.update(chunk);
        Ok(())
    }

    pub fn finish(self) -> Result<(), InstallError> {
        if self.received != self.expected_size {
            return Err(InstallError::Partial {
                expected: self.expected_size,
                received: self.received,
            });
        }
        let hex: String = self
            .hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if hex == self.expected_sha256 {
            Ok(())
        } else {
            Err(InstallError::ChecksumMismatch)
        }
    }
}

/// Checks a complete archive in memory against its manifest entry.
pub fn verify(bytes: &[u8], artifact: &Artifact) -> Result<(), InstallError> {
    let mut check = DownloadCheck::new(artifact);
    check.update(bytes)?;
    check.finish()
}

/// Checks an archive on disk against its manifest entry, reading it in chunks.
pub fn verify_file(path: &Path, artifact: &Artifact) -> Result<(), InstallError> {
    let mut file = std::fs::File::open(path)?;
    let mut check = DownloadCheck::new(artifact);
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        check.update(&buffer[..read])?;
    }
    check.finish()
}

/// Writes `chunks` to `writer` while checking them, flushing at the end. A chunk error is the
/// download breaking off; a write error is the disk (full, or otherwise failing).
/// `on_progress` gets (received, total) bytes after each chunk is written.
pub async fn copy_checked<S, E, W>(
    chunks: S,
    writer: &mut W,
    artifact: &Artifact,
    on_progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<(), InstallError>
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, E>>,
    E: std::fmt::Display,
    W: tokio::io::AsyncWrite + Unpin,
{
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut chunks = std::pin::pin!(chunks);
    let mut check = DownloadCheck::new(artifact);
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            tracing::warn!(
                received = check.received,
                "engine download broke off: {error}"
            );
            InstallError::Partial {
                expected: check.expected_size,
                received: check.received,
            }
        })?;
        check.update(&chunk)?;
        writer.write_all(&chunk).await?;
        on_progress(check.received, check.expected_size);
    }
    writer.flush().await?;
    check.finish()
}

/// Removes what an interrupted install left: part files, staging dirs and pointer temp files.
pub fn clean_leftovers(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(engine_root(data_dir)) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed {
            tracing::warn!(path = %path.display(), "could not remove engine install leftover: {error}");
        }
    }
}

/// A fresh part file path for a download.
pub fn part_path(data_dir: &Path) -> PathBuf {
    engine_root(data_dir).join(format!(".download-{}.part", uuid::Uuid::new_v4()))
}

/// Unpacks a verified archive file into its version directory and makes it the active engine.
pub fn install_archive(
    archive: &Path,
    data_dir: &Path,
    version: &str,
    sha256: &str,
    executable: &str,
) -> Result<PathBuf, InstallError> {
    let root = engine_root(data_dir);
    std::fs::create_dir_all(&root)?;
    let name = format!(
        "{version}_{}",
        sha256
            .trim()
            .get(..12)
            .unwrap_or(sha256)
            .to_ascii_lowercase()
    );
    if !is_single_component(&name) {
        return Err(InstallError::BadManifest {
            detail: format!("bad version {version}"),
        });
    }
    let target = root.join(&name);
    if !target.join(COMPLETE_MARKER).is_file() {
        let file = std::fs::File::open(archive)?;
        let staging = root.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        let result = unpack_into(file, &staging, executable).and_then(|()| {
            if target.exists() {
                std::fs::remove_dir_all(&target)?;
            }
            Ok(std::fs::rename(&staging, &target)?)
        });
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result?;
    }
    activate(data_dir, &name)?;
    match std::fs::remove_file(data_dir.join(REMOVED_MARKER)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    Ok(target)
}

/// Unpacks an in-memory archive (tests, local tools) the same way as [`install_archive`].
pub fn unpack(bytes: &[u8], data_dir: &Path, executable: &str) -> Result<PathBuf, InstallError> {
    let root = engine_root(data_dir);
    std::fs::create_dir_all(&root)?;
    let archive = part_path(data_dir);
    std::fs::write(&archive, bytes)?;
    let sha: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let result = install_archive(&archive, data_dir, ENGINE_VERSION, &sha, executable);
    let _ = std::fs::remove_file(&archive);
    result
}

/// The bundled engine payload inside the app's resources (staged by
/// `scripts/browser-engine/stage-engine.mjs`): the platform's verified zip plus the
/// `payload.json` record (version, sha256, size) the staging script wrote from the signed
/// manifest. `resource_dir` is the app's resource root; a build without the payload (a dev
/// build, or any bundle assembled without `FERRYX_BUNDLE_ENGINE=1`) has no such directory and
/// this returns `None`, leaving the on-demand download as the install path.
pub fn bundled_payload(resource_dir: &Path) -> Option<(PathBuf, Artifact)> {
    let dir = resource_dir.join("browser-engine").join(platform_key()?);
    let zip = dir.join("engine.zip");
    let record = dir.join("payload.json");
    if !zip.is_file() || !record.is_file() {
        return None;
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PayloadRecord {
        version: String,
        sha256: String,
        size: u64,
    }
    let record: PayloadRecord = serde_json::from_slice(&std::fs::read(record).ok()?).ok()?;
    if record.version != ENGINE_VERSION {
        return None;
    }
    Some((
        zip,
        Artifact {
            url: String::new(),
            sha256: record.sha256,
            size: record.size,
        },
    ))
}

/// Installs the engine bundled inside the app's resources, so a clean-machine first run needs
/// no download. The staged zip is re-verified against the size and SHA-256 the ed25519-signed
/// manifest pinned (the staging script wrote them from the verified manifest), exactly as a
/// downloaded archive is verified, and unpacked with the same `install_archive` path, which
/// writes the `active` pointer. A tampered or stale bundle resource fails verification and the
/// caller falls back to the on-demand path; nothing is installed from it. Returns `None` when
/// this build carries no payload or the platform has no engine.
pub fn install_bundled(
    data_dir: &Path,
    resource_dir: &Path,
    executable: &str,
) -> Result<Option<PathBuf>, InstallError> {
    if active_dir(data_dir).is_some() {
        return Ok(None);
    }
    let Some((zip, artifact)) = bundled_payload(resource_dir) else {
        return Ok(None);
    };
    let _guard = InstallGuard::acquire()?;
    clean_leftovers(data_dir);
    verify_file(&zip, &artifact)?;
    let dir = install_archive(&zip, data_dir, ENGINE_VERSION, &artifact.sha256, executable)?;
    tracing::info!(dir = %dir.display(), "installed the bundled Chromium engine");
    Ok(Some(dir))
}

/// A bundled-engine install: [`install_bundled`] or a run's own [`auto_install_bundled`].
pub type BundledInstall = fn(&Path, &Path, &str) -> Result<Option<PathBuf>, InstallError>;

/// The bundled install a run makes on its own (its first tab or status read): skipped while the
/// user's removal stands, so only an explicit install (Settings' Restore or update) brings the
/// engine back. A fresh install has no marker and installs as [`install_bundled`] does.
pub fn auto_install_bundled(
    data_dir: &Path,
    resource_dir: &Path,
    executable: &str,
) -> Result<Option<PathBuf>, InstallError> {
    if data_dir.join(REMOVED_MARKER).exists() {
        return Ok(None);
    }
    install_bundled(data_dir, resource_dir, executable)
}

/// Points `active` at `name`, keeps the engine it replaces as `previous`, removes the rest.
fn activate(data_dir: &Path, name: &str) -> Result<(), InstallError> {
    let root = engine_root(data_dir);
    let current = read_pointer(&root, ACTIVE_POINTER).or_else(|| {
        root.join(ENGINE_VERSION)
            .is_dir()
            .then(|| ENGINE_VERSION.to_string())
    });
    write_pointer(&root, ACTIVE_POINTER, name)?;
    let previous = match current {
        Some(current) if current != name => {
            write_pointer(&root, PREVIOUS_POINTER, &current)?;
            Some(current)
        }
        _ => read_pointer(&root, PREVIOUS_POINTER).filter(|previous| previous != name),
    };
    prune(&root, &[Some(name), previous.as_deref()]);
    Ok(())
}

/// Removes engine directories other than `keep`. One still in use (an open engine on Windows)
/// stays until the next install.
fn prune(root: &Path, keep: &[Option<&str>]) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().is_dir() || keep.contains(&Some(name.as_str())) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(dir = %entry.path().display(), "could not remove an older engine: {error}");
        }
    }
}

/// The kept earlier engine, when it is complete and this build can run it.
fn rollback_target(data_dir: &Path, executable: &str) -> Option<PathBuf> {
    let root = engine_root(data_dir);
    let name = read_pointer(&root, PREVIOUS_POINTER)?;
    let dir = root.join(&name);
    (is_supported_dir(&name) && dir.join(executable).is_file()).then_some(dir)
}

/// Makes the kept earlier engine active again; the one it replaces becomes the kept one.
pub fn rollback(data_dir: &Path, executable: &str) -> Result<EngineStatus, InstallError> {
    let _guard = InstallGuard::acquire()?;
    let root = engine_root(data_dir);
    let target = rollback_target(data_dir, executable).ok_or(InstallError::NoRollback)?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or(InstallError::NoRollback)?;
    let current = read_pointer(&root, ACTIVE_POINTER);
    write_pointer(&root, ACTIVE_POINTER, &name)?;
    match current {
        Some(current) => write_pointer(&root, PREVIOUS_POINTER, &current)?,
        None => std::fs::remove_file(root.join(PREVIOUS_POINTER))?,
    }
    Ok(status(data_dir, executable))
}

/// Removes every installed engine and the pointers (the user's Remove), and records the removal
/// so later runs do not reinstall the bundled engine on their own.
pub fn remove_all(data_dir: &Path) -> Result<(), InstallError> {
    let _guard = InstallGuard::acquire()?;
    let root = engine_root(data_dir);
    if root.exists() {
        std::fs::remove_dir_all(&root)?;
    }
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(data_dir.join(REMOVED_MARKER), b"")?;
    Ok(())
}

const UNPACK_COPY_BUF_BYTES: usize = 256 * 1024;

fn copy_with_buf(
    reader: &mut impl Read,
    writer: &mut impl std::io::Write,
    buf: &mut [u8],
) -> std::io::Result<()> {
    loop {
        match reader.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => writer.write_all(&buf[..n])?,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn unpack_into(
    reader: impl Read + std::io::Seek,
    staging: &Path,
    executable: &str,
) -> Result<(), InstallError> {
    let bad = |error: zip::result::ZipError| InstallError::BadArchive {
        detail: error.to_string(),
    };
    let mut archive = zip::ZipArchive::new(reader).map_err(bad)?;
    std::fs::create_dir_all(staging)?;
    // Links are made after every other entry, so no entry is written through one.
    let mut links = Vec::new();
    // Single reusable 256 KiB copy buffer avoids 8 KiB syscall storms and per-file allocations;
    // durability is anchored once on COMPLETE_MARKER + staging dir sync below.
    let mut copy_buf = vec![0u8; UNPACK_COPY_BUF_BYTES];
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(bad)?;
        let relative = safe_relative(entry.name()).ok_or_else(|| InstallError::BadArchive {
            detail: format!("unsafe entry {}", entry.name()),
        })?;
        if entry.is_symlink() {
            let mut target = String::new();
            entry.read_to_string(&mut target)?;
            if !link_stays_inside(&relative, &target) {
                return Err(InstallError::BadArchive {
                    detail: format!("symlink entry {} points outside the engine", entry.name()),
                });
            }
            links.push((relative, target));
            continue;
        }
        let path = staging.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&path)?;
        copy_with_buf(&mut entry, &mut out, &mut copy_buf)?;
        // The engine and its helper apps must stay executable on Unix.
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    for (relative, target) in links {
        restore_link(staging, &relative, &target)?;
    }
    if !staging.join(executable).is_file() {
        return Err(InstallError::MissingExecutable {
            executable: executable.to_string(),
        });
    }
    std::fs::File::create(staging.join(COMPLETE_MARKER))?.sync_all()?;
    // Some volumes refuse to sync a directory; the synced files and marker still stand.
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(staging).and_then(|dir| dir.sync_all()) {
        tracing::warn!(dir = %staging.display(), "could not sync the unpacked engine dir: {error}");
    }
    Ok(())
}

/// Whether `target`, resolved against the parent of the link at `relative`, stays inside the
/// unpack dir without passing above it. `..` may only lead the target: after a name it could
/// climb out of another link's target, which a lexical check cannot follow.
fn link_stays_inside(relative: &Path, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    let mut depth = relative.components().count().saturating_sub(1);
    let mut descended = false;
    for component in Path::new(target).components() {
        match component {
            Component::Normal(_) => {
                depth += 1;
                descended = true;
            }
            Component::CurDir => {}
            Component::ParentDir if descended => return false,
            Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Makes a checked link. One under another link would resolve from somewhere other than where it
/// was checked, and one over another entry would replace it; both are refused.
#[cfg(unix)]
fn restore_link(staging: &Path, relative: &Path, target: &str) -> Result<(), InstallError> {
    let is_link = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
    };
    let path = staging.join(relative);
    if relative
        .ancestors()
        .skip(1)
        .any(|ancestor| is_link(&staging.join(ancestor)))
    {
        return Err(InstallError::BadArchive {
            detail: format!(
                "symlink entry {} is inside another symlink",
                relative.display()
            ),
        });
    }
    if path.symlink_metadata().is_ok() {
        return Err(InstallError::BadArchive {
            detail: format!(
                "symlink entry {} replaces another entry",
                relative.display()
            ),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(target, &path)?;
    Ok(())
}

/// Engines for this platform carry no symlinks; one would otherwise become a regular file.
#[cfg(not(unix))]
fn restore_link(_staging: &Path, relative: &Path, _target: &str) -> Result<(), InstallError> {
    Err(InstallError::BadArchive {
        detail: format!("symlink entry {}", relative.display()),
    })
}

fn safe_relative(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The manifest location; `FERRYX_BROWSER_ENGINE_MANIFEST_URL` points a test or staging build
/// at another server. The signature is at the same URL plus `.sig`.
pub fn manifest_url() -> String {
    std::env::var("FERRYX_BROWSER_ENGINE_MANIFEST_URL").unwrap_or_else(|_| MANIFEST_URL.to_string())
}

/// One install at a time: a second request while one runs is refused, not interleaved.
static INSTALLING: AtomicBool = AtomicBool::new(false);

pub struct InstallGuard(());

impl InstallGuard {
    pub fn acquire() -> Result<Self, InstallError> {
        INSTALLING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self(()))
            .map_err(|_| InstallError::Busy)
    }
}

impl Drop for InstallGuard {
    fn drop(&mut self) {
        INSTALLING.store(false, Ordering::Release);
    }
}

/// Downloads the published manifest and its detached signature and verifies it against the
/// trusted keys. Nothing is installed: the update check reads only this, and the install reads it
/// before the archive.
pub async fn fetch_manifest(
    client: &reqwest::Client,
    platform: &str,
) -> Result<Manifest, InstallError> {
    let network = |error: reqwest::Error| InstallError::Network {
        detail: error.to_string(),
    };
    let url = manifest_url();
    let manifest = client.get(&url).send().await.map_err(network)?;
    // No manifest at the pinned release means no engine is published for this build yet; that
    // is not a connection problem, and telling the user to check the connection misleads them.
    if manifest.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(InstallError::Unsupported {
            platform: platform.to_string(),
        });
    }
    let manifest = manifest
        .error_for_status()
        .map_err(network)?
        .bytes()
        .await
        .map_err(network)?;
    let signature = client
        .get(format!("{url}.sig"))
        .send()
        .await
        .map_err(network)?;
    if signature.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(InstallError::Unsigned);
    }
    let signature = signature
        .error_for_status()
        .map_err(network)?
        .text()
        .await
        .map_err(network)?;
    verify_manifest(&manifest, &signature, &trusted_keys())
}

/// What the on-demand manifest (the upgrade channel next to the bundled engine) offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
    /// The engine version the manifest publishes for this platform.
    pub latest: String,
    /// Installing it would change the active engine (none is active, or another version is).
    pub available: bool,
}

/// Compares a verified manifest with the active engine. The manifest must be for the pinned
/// [`ENGINE_VERSION`] and carry this platform, exactly as an install requires, so an update the
/// check offers is one the install accepts.
pub fn update_check(
    manifest: &Manifest,
    platform: &str,
    installed: Option<&str>,
) -> Result<UpdateCheck, InstallError> {
    select_artifact(manifest, platform)?;
    Ok(UpdateCheck {
        latest: manifest.version.clone(),
        available: installed != Some(manifest.version.as_str()),
    })
}

/// Fetches the signed manifest and reports whether it offers an engine other than `installed`.
/// Makes network calls only; the caller reads the installed version off the async workers.
pub async fn check_update(installed: Option<&str>) -> Result<UpdateCheck, InstallError> {
    let platform = platform_key().ok_or_else(|| InstallError::Unsupported {
        platform: std::env::consts::OS.to_string(),
    })?;
    let client =
        http_client(CONNECT_TIMEOUT, READ_TIMEOUT).map_err(|error| InstallError::Network {
            detail: error.to_string(),
        })?;
    let manifest = fetch_manifest(&client, platform).await?;
    update_check(&manifest, platform, installed)
}

/// A verified archive on disk, ready for [`install_archive`]. The caller removes `path`.
pub struct Downloaded {
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
}

/// Downloads and verifies the signed manifest, then streams this platform's archive into a part
/// file under the engine root, verifying it on the way. A failed download leaves no part file.
/// `on_progress` gets (received, total) archive bytes as they are written.
pub async fn download(
    client: &reqwest::Client,
    data_dir: &Path,
    on_progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<Downloaded, InstallError> {
    let platform = platform_key().ok_or_else(|| InstallError::Unsupported {
        platform: std::env::consts::OS.to_string(),
    })?;
    let network = |error: reqwest::Error| InstallError::Network {
        detail: error.to_string(),
    };
    let manifest = fetch_manifest(client, platform).await?;
    let artifact = select_artifact(&manifest, platform)?;
    let response = client
        .get(&artifact.url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(network)?;
    tokio::fs::create_dir_all(engine_root(data_dir)).await?;
    let path = part_path(data_dir);
    let result = async {
        let mut file = tokio::fs::File::create(&path).await?;
        copy_checked(response.bytes_stream(), &mut file, &artifact, on_progress).await
    }
    .await;
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(error);
    }
    Ok(Downloaded {
        path,
        version: manifest.version,
        sha256: artifact.sha256,
    })
}

/// Downloads and installs the published engine for this platform, keeping the engine it
/// replaces for rollback: one install at a time, an interrupted install's leftovers cleaned
/// first, the verified archive unpacked and made active, and its download removed.
/// `on_progress` hears (received, total) archive bytes whenever the download moved by at least
/// 1%, and when it is complete. Returns the new engine's directory.
pub async fn install_published(
    data_dir: &Path,
    executable: &'static str,
    on_progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<PathBuf, InstallError> {
    let guard = InstallGuard::acquire()?;
    let client =
        http_client(CONNECT_TIMEOUT, READ_TIMEOUT).map_err(|error| InstallError::Network {
            detail: error.to_string(),
        })?;
    let cleanup_dir = data_dir.to_path_buf();
    blocking(move || {
        clean_leftovers(&cleanup_dir);
        Ok(())
    })
    .await?;
    let mut last_percent: Option<u64> = None;
    let mut throttled = |received: u64, total: u64| {
        let percent = received
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(100);
        if last_percent.is_some_and(|last| percent <= last) && received < total {
            return;
        }
        last_percent = Some(percent);
        on_progress(received, total);
    };
    let downloaded = download(&client, data_dir, &mut throttled).await?;
    let data_dir = data_dir.to_path_buf();
    blocking(move || {
        let _guard = guard;
        let installed = install_archive(
            &downloaded.path,
            &data_dir,
            &downloaded.version,
            &downloaded.sha256,
            executable,
        );
        if let Err(error) = std::fs::remove_file(&downloaded.path) {
            tracing::warn!(path = %downloaded.path.display(), "could not remove the engine download: {error}");
        }
        installed
    })
    .await
}

/// Runs disk work of an install off the async workers.
async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, InstallError> + Send + 'static,
) -> Result<T, InstallError> {
    ferryx_foundation::blocking::run_blocking(move || Ok(operation()))
        .await
        .map_err(|error| InstallError::Io {
            detail: error.message,
        })?
}

/// Why a tab that should have used Chromium opened in the system webview instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineFallbackNotice {
    pub browser_id: String,
    pub message: String,
}

static FALLBACKS: LazyLock<Mutex<HashMap<String, EngineFallbackNotice>>> =
    LazyLock::new(Default::default);

/// Remembers that `browser_id` fell back, until its pane takes the notice.
pub fn record_fallback(browser_id: &str, message: &str) -> EngineFallbackNotice {
    let notice = EngineFallbackNotice {
        browser_id: browser_id.to_string(),
        message: message.to_string(),
    };
    FALLBACKS
        .lock()
        .insert(browser_id.to_string(), notice.clone());
    notice
}

pub fn take_fallback(browser_id: &str) -> Option<EngineFallbackNotice> {
    FALLBACKS.lock().remove(browser_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::Write;

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        for (name, body) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("start entry");
            writer.write_all(body).expect("write entry");
        }
        writer.finish().expect("finish zip");
        out.into_inner()
    }

    fn sha_of(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn artifact_for(bytes: &[u8]) -> Artifact {
        Artifact {
            url: "https://example.invalid/engine.zip".into(),
            sha256: sha_of(bytes),
            size: bytes.len() as u64,
        }
    }

    fn signed(manifest: &[u8], key: &SigningKey) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(key.sign(manifest).to_bytes())
    }

    fn manifest_json() -> Vec<u8> {
        format!(
            r#"{{"version":"{ENGINE_VERSION}","platforms":{{"macos-aarch64":{{"url":"https://example.invalid/e.zip","sha256":"{}","size":1}}}}}}"#,
            "a".repeat(64)
        )
        .into_bytes()
    }

    fn leftovers(data: &Path) -> Vec<String> {
        std::fs::read_dir(engine_root(data))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_manifest_signed_by_a_trusted_key_is_accepted() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let manifest = manifest_json();
        let parsed = verify_manifest(&manifest, &signed(&manifest, &key), &[key.verifying_key()])
            .expect("verified");
        assert_eq!(parsed.version, ENGINE_VERSION);
        assert!(parsed.platforms.contains_key("macos-aarch64"));
    }

    #[test]
    fn bad_signatures_and_unsigned_manifests_are_refused() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let manifest = manifest_json();
        let signature = signed(&manifest, &key);
        let trusted = [key.verifying_key()];
        assert_eq!(
            verify_manifest(&manifest, "", &trusted),
            Err(InstallError::Unsigned)
        );
        assert_eq!(
            verify_manifest(&manifest, "  \n", &trusted),
            Err(InstallError::Unsigned)
        );
        assert_eq!(
            verify_manifest(&manifest, "not base64!", &trusted),
            Err(InstallError::BadSignature)
        );
        assert_eq!(
            verify_manifest(&manifest, &signed(&manifest, &other), &trusted),
            Err(InstallError::BadSignature)
        );
        let mut tampered = manifest.clone();
        let at = tampered.len() - 3;
        tampered[at] = b'2';
        assert_eq!(
            verify_manifest(&tampered, &signature, &trusted),
            Err(InstallError::BadSignature)
        );
        assert_eq!(
            verify_manifest(&manifest, &signature, &[]),
            Err(InstallError::BadSignature)
        );
    }

    #[test]
    fn public_keys_parse_from_base64_only_at_full_length() {
        use base64::Engine as _;
        let key = SigningKey::from_bytes(&[9; 32]).verifying_key();
        let encoded = base64::engine::general_purpose::STANDARD.encode(key.as_bytes());
        assert_eq!(parse_public_key(&format!(" {encoded}\n")), Some(key));
        assert_eq!(parse_public_key(&encoded[..20]), None);
        assert_eq!(parse_public_key("@@@"), None);
    }

    #[test]
    fn the_shipped_release_key_parses() {
        assert!(!TRUSTED_MANIFEST_KEYS.is_empty());
        for encoded in TRUSTED_MANIFEST_KEYS {
            assert!(
                parse_public_key(encoded).is_some(),
                "{encoded} is not an ed25519 public key"
            );
        }
    }

    #[test]
    fn a_manifest_signed_with_the_release_key_verifies_with_the_shipped_key() {
        // Published manifests signed by `release-engine.mjs manifest` with a release private key
        // (which stays off the repository), checked against the compiled-in public keys only:
        // browser-engine-156.2.0-ferryx.3 (current key) and ferryx.2 (previous key, still listed).
        let fixtures: [(&[u8], &str); 2] = [
            (
                include_bytes!("fixtures/engine-release/manifest.json"),
                include_str!("fixtures/engine-release/manifest.json.sig"),
            ),
            (
                include_bytes!("fixtures/engine-release-previous/manifest.json"),
                include_str!("fixtures/engine-release-previous/manifest.json.sig"),
            ),
        ];
        let shipped: Vec<VerifyingKey> = TRUSTED_MANIFEST_KEYS
            .iter()
            .filter_map(|key| parse_public_key(key))
            .collect();
        let mut versions = Vec::new();
        for (manifest, signature) in fixtures {
            let parsed =
                verify_manifest(manifest, signature, &shipped).expect("release signature verifies");
            assert!(
                SUPPORTED_ENGINE_VERSIONS.contains(&parsed.version.as_str()),
                "{}",
                parsed.version
            );
            assert!(!parsed.platforms.is_empty());
            let mut tampered = manifest.to_vec();
            tampered.push(b'\n');
            assert_eq!(
                verify_manifest(&tampered, signature, &shipped),
                Err(InstallError::BadSignature)
            );
            versions.push(parsed.version);
        }
        // The current fixture is the manifest this build installs.
        assert_eq!(versions[0], ENGINE_VERSION);
    }

    #[test]
    fn verify_accepts_matching_and_rejects_changed_archives() {
        let bytes = zip_of(&[("engine.exe", b"x")]);
        let artifact = artifact_for(&bytes);
        assert_eq!(verify(&bytes, &artifact), Ok(()));
        let mut flipped = bytes.clone();
        flipped[0] ^= 1;
        assert_eq!(
            verify(&flipped, &artifact),
            Err(InstallError::ChecksumMismatch)
        );
        assert!(matches!(
            verify(&bytes[1..], &artifact),
            Err(InstallError::Partial { .. })
        ));
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(
            verify(&longer, &artifact),
            Err(InstallError::Oversized { .. })
        ));
    }

    #[test]
    fn verify_file_reads_the_archive_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = vec![5u8; 200_000];
        let path = dir.path().join("engine.zip");
        std::fs::write(&path, &bytes).expect("write");
        assert_eq!(verify_file(&path, &artifact_for(&bytes)), Ok(()));
        let mut other = bytes.clone();
        other[150_000] = 6;
        assert_eq!(
            verify_file(&path, &artifact_for(&other)),
            Err(InstallError::ChecksumMismatch)
        );
    }

    #[test]
    fn only_engines_built_with_off_screen_tabs_paint_off_screen() {
        assert!(!supports_offscreen(Path::new(
            "/data/browser-engine/156.2.0-ferryx.1_0123456789ab"
        )));
        assert!(!supports_offscreen(Path::new(
            "/data/browser-engine/156.2.0-ferryx.1"
        )));
        // The published ferryx.2 predates off-screen tabs on every OS; ferryx.3 paints them.
        assert!(!supports_offscreen(Path::new(
            "/data/browser-engine/156.2.0-ferryx.2_0123456789ab"
        )));
        assert!(supports_offscreen(Path::new(
            "/data/browser-engine/156.2.0-ferryx.3_0123456789ab"
        )));
        assert!(supports_offscreen(Path::new(
            "/home/dev/ferryx/target/engine"
        )));
        // The version a too-old engine is told to upgrade to is itself capable.
        assert!(version_supports_offscreen(FIRST_OFFSCREEN_VERSION));
    }

    #[test]
    fn an_engine_this_session_cannot_run_is_reported_inactive() {
        let installed = EngineStatus::Installed {
            version: ENGINE_VERSION.into(),
            previous: None,
            inactive: None,
            inactive_detail: None,
        };
        assert_eq!(
            serde_json::to_value(&installed).expect("json"),
            serde_json::json!({ "state": "installed", "version": ENGINE_VERSION, "previous": null })
        );
        let inactive = mark_inactive(installed.clone(), Some(Inactive::new("wayland-session")));
        assert_eq!(
            serde_json::to_value(&inactive).expect("json"),
            serde_json::json!({ "state": "installed", "version": ENGINE_VERSION, "previous": null, "inactive": "wayland-session" })
        );
        // A typed cause rides along without changing the token the UI branches on.
        let detailed = mark_inactive(
            installed.clone(),
            Some(Inactive {
                reason: "wayland-session",
                detail: Some("no-wp-viewporter"),
            }),
        );
        assert_eq!(
            serde_json::to_value(&detailed).expect("json"),
            serde_json::json!({
                "state": "installed",
                "version": ENGINE_VERSION,
                "previous": null,
                "inactive": "wayland-session",
                "inactiveDetail": "no-wp-viewporter"
            })
        );
        assert_eq!(mark_inactive(installed.clone(), None), installed);
        assert_eq!(
            mark_inactive(
                EngineStatus::NotInstalled,
                Some(Inactive::new("wayland-session"))
            ),
            EngineStatus::NotInstalled
        );
    }

    #[test]
    fn manifest_for_another_version_is_refused() {
        let manifest = Manifest {
            version: "1.0.0".into(),
            platforms: [("windows-x86_64".to_string(), artifact_for(b"z"))].into(),
        };
        assert!(matches!(
            select_artifact(&manifest, "windows-x86_64"),
            Err(InstallError::VersionMismatch { .. })
        ));
        let current = Manifest {
            version: ENGINE_VERSION.into(),
            ..manifest
        };
        assert!(select_artifact(&current, "windows-x86_64").is_ok());
        assert_eq!(
            select_artifact(&current, "linux-x86_64"),
            Err(InstallError::Unsupported {
                platform: "linux-x86_64".into()
            })
        );
    }

    type Chunks = futures_util::stream::Iter<std::vec::IntoIter<Result<bytes::Bytes, String>>>;

    fn chunks(parts: Vec<Result<&'static str, &'static str>>) -> Chunks {
        futures_util::stream::iter(
            parts
                .into_iter()
                .map(|part| {
                    part.map(|text| bytes::Bytes::from_static(text.as_bytes()))
                        .map_err(str::to_string)
                })
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn a_complete_download_is_written_and_verified() {
        let artifact = artifact_for(b"hello world");
        let mut out = Vec::new();
        copy_checked(
            chunks(vec![Ok("hello "), Ok("world")]),
            &mut out,
            &artifact,
            &mut |_, _| {},
        )
        .await
        .expect("copied");
        assert_eq!(out, b"hello world");
    }

    #[tokio::test]
    async fn a_download_reports_its_progress_after_each_chunk() {
        let artifact = artifact_for(b"hello world");
        let mut out = Vec::new();
        let mut seen = Vec::new();
        copy_checked(
            chunks(vec![Ok("hel"), Ok("lo "), Ok("world")]),
            &mut out,
            &artifact,
            &mut |received, total| seen.push((received, total)),
        )
        .await
        .expect("copied");
        assert_eq!(seen, vec![(3, 11), (6, 11), (11, 11)]);

        let mut seen = Vec::new();
        let mut out = Vec::new();
        let broken = copy_checked(
            chunks(vec![Ok("hello "), Err("connection reset")]),
            &mut out,
            &artifact,
            &mut |received, total| seen.push((received, total)),
        )
        .await;
        assert!(matches!(broken, Err(InstallError::Partial { .. })));
        assert_eq!(seen, vec![(6, 11)]);
    }

    #[tokio::test]
    async fn a_download_that_breaks_off_or_ends_early_is_partial() {
        let artifact = artifact_for(b"hello world");
        let mut out = Vec::new();
        assert_eq!(
            copy_checked(
                chunks(vec![Ok("hello "), Err("connection reset")]),
                &mut out,
                &artifact,
                &mut |_, _| {}
            )
            .await,
            Err(InstallError::Partial {
                expected: 11,
                received: 6
            })
        );
        let mut out = Vec::new();
        assert_eq!(
            copy_checked(
                chunks(vec![Ok("hello")]),
                &mut out,
                &artifact,
                &mut |_, _| {}
            )
            .await,
            Err(InstallError::Partial {
                expected: 11,
                received: 5
            })
        );
    }

    #[tokio::test]
    async fn a_changed_or_oversized_download_is_refused() {
        let artifact = artifact_for(b"hello world");
        let mut out = Vec::new();
        assert_eq!(
            copy_checked(
                chunks(vec![Ok("hello World")]),
                &mut out,
                &artifact,
                &mut |_, _| {}
            )
            .await,
            Err(InstallError::ChecksumMismatch)
        );
        let mut out = Vec::new();
        assert_eq!(
            copy_checked(
                chunks(vec![Ok("hello world"), Ok("!")]),
                &mut out,
                &artifact,
                &mut |_, _| {}
            )
            .await,
            Err(InstallError::Oversized { expected: 11 })
        );
    }

    /// A writer on a full volume.
    struct FullDisk;

    impl tokio::io::AsyncWrite for FullDisk {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::StorageFull)))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_full_disk_is_reported_as_disk_full() {
        let artifact = artifact_for(b"hello world");
        assert!(matches!(
            copy_checked(
                chunks(vec![Ok("hello world")]),
                &mut FullDisk,
                &artifact,
                &mut |_, _| {}
            )
            .await,
            Err(InstallError::DiskFull { .. })
        ));
        #[cfg(unix)]
        assert!(is_disk_full(&std::io::Error::from_raw_os_error(
            libc::ENOSPC
        )));
        #[cfg(windows)]
        assert!(is_disk_full(&std::io::Error::from_raw_os_error(112)));
        assert!(!is_disk_full(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn install_errors_serialize_with_a_reason_tag() {
        let value = serde_json::to_value(InstallError::Partial {
            expected: 9,
            received: 3,
        })
        .expect("json");
        assert_eq!(
            value,
            serde_json::json!({ "reason": "partial", "expected": 9, "received": 3 })
        );
        let value = serde_json::to_value(InstallError::BadSignature).expect("json");
        assert_eq!(value, serde_json::json!({ "reason": "badSignature" }));
    }

    #[test]
    fn unpack_installs_into_a_version_dir_and_leaves_no_staging() {
        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_of(&[("engine.exe", b"bin"), ("locales/en-US.pak", b"pak")]);
        let dir = unpack(&bytes, data.path(), "engine.exe").expect("unpack");
        assert_eq!(dir, install_dir(data.path()));
        assert_eq!(
            std::fs::read(dir.join("locales/en-US.pak")).expect("pak"),
            b"pak"
        );
        assert!(dir.join(COMPLETE_MARKER).is_file());
        assert!(
            leftovers(data.path()).is_empty(),
            "{:?}",
            leftovers(data.path())
        );
        assert_eq!(
            status_for_any_platform(data.path(), "engine.exe"),
            Some((ENGINE_VERSION.to_string(), None))
        );
    }

    /// `status` reports `Unsupported` on platforms without a build; tests check the install.
    fn status_for_any_platform(data: &Path, executable: &str) -> Option<(String, Option<String>)> {
        let active = active_dir(data).filter(|dir| dir.join(executable).is_file())?;
        Some((
            dir_version(&active),
            rollback_target(data, executable).map(|dir| dir_version(&dir)),
        ))
    }

    #[test]
    fn reinstalling_repairs_a_damaged_engine_dir() {
        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_of(&[("engine.exe", b"bin"), ("locales/en-US.pak", b"pak")]);
        let dir = unpack(&bytes, data.path(), "engine.exe").expect("first");
        std::fs::remove_file(dir.join("locales/en-US.pak")).expect("damage");
        std::fs::remove_file(dir.join(COMPLETE_MARKER)).expect("unmark");
        let again = unpack(&bytes, data.path(), "engine.exe").expect("again");
        assert_eq!(again, dir);
        assert_eq!(
            std::fs::read(dir.join("locales/en-US.pak")).expect("pak"),
            b"pak"
        );
        assert!(dir.join(COMPLETE_MARKER).is_file());
        assert!(
            leftovers(data.path()).is_empty(),
            "{:?}",
            leftovers(data.path())
        );
    }

    /// A zip with `links` (name, target) first, then `files` and an `engine.exe`.
    fn zip_with_links(links: &[(&str, &str)], files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        for (name, target) in links {
            writer
                .add_symlink(*name, *target, zip::write::SimpleFileOptions::default())
                .expect("symlink entry");
        }
        let mut files = files.to_vec();
        files.push(("engine.exe", &b"bin"[..]));
        for (name, body) in &files {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("start entry");
            writer.write_all(body).expect("write entry");
        }
        writer.finish().expect("finish zip");
        out.into_inner()
    }

    /// A refused archive leaves no staging dir, version dir or pointer behind.
    fn assert_nothing_installed(data: &Path) {
        let entries: Vec<_> = std::fs::read_dir(engine_root(data))
            .expect("root")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert!(entries.is_empty(), "{entries:?}");
        assert_eq!(active_dir(data), None);
    }

    #[cfg(unix)]
    #[test]
    fn unpack_restores_symlinks_that_stay_inside_the_engine() {
        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_with_links(&[("Versions/Current", "A")], &[("Versions/A/x", b"x")]);
        let dir = unpack(&bytes, data.path(), "engine.exe").expect("unpack");
        let link = dir.join("Versions/Current");
        assert!(link
            .symlink_metadata()
            .expect("link")
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_link(&link).expect("target"), Path::new("A"));
        assert_eq!(
            std::fs::read(link.join("x")).expect("through the link"),
            b"x"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unpack_rejects_symlinks_that_leave_the_engine() {
        for target in ["/etc", "../../escape", "../..", "A/../../.."] {
            let data = tempfile::tempdir().expect("tempdir");
            let bytes = zip_with_links(&[("Versions/Current", target)], &[]);
            assert_eq!(
                unpack(&bytes, data.path(), "engine.exe"),
                Err(InstallError::BadArchive {
                    detail: "symlink entry Versions/Current points outside the engine".into()
                }),
                "{target}"
            );
            assert_nothing_installed(data.path());
        }
    }

    #[cfg(unix)]
    #[test]
    fn unpack_never_writes_through_a_symlinked_dir() {
        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_with_links(&[("lib", "A")], &[("A/keep", b"k"), ("lib/x", b"x")]);
        assert_eq!(
            unpack(&bytes, data.path(), "engine.exe"),
            Err(InstallError::BadArchive {
                detail: "symlink entry lib replaces another entry".into()
            })
        );
        assert_nothing_installed(data.path());

        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_with_links(
            &[("Versions", "real"), ("Versions/Current", "B")],
            &[("real/B/x", b"x")],
        );
        assert_eq!(
            unpack(&bytes, data.path(), "engine.exe"),
            Err(InstallError::BadArchive {
                detail: "symlink entry Versions/Current is inside another symlink".into()
            })
        );
        assert_nothing_installed(data.path());
    }

    #[cfg(not(unix))]
    #[test]
    fn unpack_rejects_symlinks_where_they_cannot_be_restored() {
        let data = tempfile::tempdir().expect("tempdir");
        let bytes = zip_with_links(&[("Versions/Current", "A")], &[("Versions/A/x", b"x")]);
        assert!(matches!(
            unpack(&bytes, data.path(), "engine.exe"),
            Err(InstallError::BadArchive { .. })
        ));
        assert_nothing_installed(data.path());
    }

    #[test]
    fn unpack_rejects_escaping_entries_and_missing_executable() {
        let data = tempfile::tempdir().expect("tempdir");
        let escaping = zip_of(&[("../evil.exe", b"x"), ("engine.exe", b"bin")]);
        assert!(matches!(
            unpack(&escaping, data.path(), "engine.exe"),
            Err(InstallError::BadArchive { .. })
        ));
        assert!(!engine_root(data.path()).join("evil.exe").exists());
        assert!(!data.path().join("evil.exe").exists());
        let incomplete = zip_of(&[("readme.txt", b"x")]);
        assert_eq!(
            unpack(&incomplete, data.path(), "engine.exe"),
            Err(InstallError::MissingExecutable {
                executable: "engine.exe".into()
            })
        );
        assert_eq!(active_dir(data.path()), None);
        assert!(
            leftovers(data.path()).is_empty(),
            "{:?}",
            leftovers(data.path())
        );
    }

    #[test]
    fn a_failed_install_keeps_the_active_engine() {
        let data = tempfile::tempdir().expect("tempdir");
        let good =
            unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe").expect("first");
        assert!(unpack(b"not a zip", data.path(), "engine.exe").is_err());
        assert_eq!(active_dir(data.path()), Some(good.clone()));
        assert_eq!(std::fs::read(good.join("engine.exe")).expect("exe"), b"v1");
    }

    #[test]
    fn installs_keep_one_previous_engine_and_roll_back_to_it() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        let first =
            unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe").expect("v1");
        let second =
            unpack(&zip_of(&[("engine.exe", b"v2")]), data.path(), "engine.exe").expect("v2");
        assert_ne!(first, second);
        assert_eq!(active_dir(data.path()), Some(second.clone()));
        assert_eq!(
            rollback_target(data.path(), "engine.exe"),
            Some(first.clone())
        );
        let third =
            unpack(&zip_of(&[("engine.exe", b"v3")]), data.path(), "engine.exe").expect("v3");
        assert!(!first.exists(), "the engine two installs back is removed");
        assert!(second.exists() && third.exists());

        rollback(data.path(), "engine.exe").expect("rollback");
        assert_eq!(active_dir(data.path()), Some(second.clone()));
        assert_eq!(
            rollback_target(data.path(), "engine.exe"),
            Some(third.clone())
        );
        assert_eq!(
            std::fs::read(install_dir(data.path()).join("engine.exe")).expect("exe"),
            b"v2"
        );
    }

    #[test]
    fn the_update_check_offers_the_pinned_engine_only_when_another_is_active() {
        let manifest = Manifest {
            version: ENGINE_VERSION.into(),
            platforms: [("linux-x86_64".to_string(), artifact_for(b"z"))].into(),
        };
        let current = update_check(&manifest, "linux-x86_64", Some(ENGINE_VERSION)).expect("check");
        assert_eq!(
            current,
            UpdateCheck {
                latest: ENGINE_VERSION.into(),
                available: false
            }
        );
        // After a rollback to an older supported engine the pinned one is offered again.
        let older = SUPPORTED_ENGINE_VERSIONS[1];
        assert!(
            update_check(&manifest, "linux-x86_64", Some(older))
                .expect("check")
                .available
        );
        assert!(
            update_check(&manifest, "linux-x86_64", None)
                .expect("check")
                .available
        );
        assert_eq!(
            serde_json::to_value(&current).expect("json"),
            serde_json::json!({ "latest": ENGINE_VERSION, "available": false })
        );
    }

    #[test]
    fn the_update_check_refuses_a_manifest_the_install_would_refuse() {
        let other = Manifest {
            version: "999.0.0-ferryx.1".into(),
            platforms: [("linux-x86_64".to_string(), artifact_for(b"z"))].into(),
        };
        assert!(matches!(
            update_check(&other, "linux-x86_64", Some(ENGINE_VERSION)),
            Err(InstallError::VersionMismatch { .. })
        ));
        let current = Manifest {
            version: ENGINE_VERSION.into(),
            ..other
        };
        assert_eq!(
            update_check(&current, "windows-x86_64", None),
            Err(InstallError::Unsupported {
                platform: "windows-x86_64".into()
            })
        );
    }

    #[test]
    fn a_rollback_restores_the_earlier_supported_engine_after_an_update() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        let root = engine_root(data.path());
        let older = format!("{}_aaaaaaaaaaaa", SUPPORTED_ENGINE_VERSIONS[1]);
        std::fs::create_dir_all(root.join(&older)).expect("older dir");
        std::fs::write(root.join(&older).join("engine.exe"), b"old").expect("older exe");
        std::fs::write(root.join(ACTIVE_POINTER), &older).expect("active pointer");
        unpack(
            &zip_of(&[("engine.exe", b"new")]),
            data.path(),
            "engine.exe",
        )
        .expect("update");
        let versions = |status: EngineStatus| match status {
            EngineStatus::Installed {
                version, previous, ..
            } => (version, previous),
            other => panic!("expected an installed engine, got {other:?}"),
        };
        let (pinned, older) = (
            ENGINE_VERSION.to_string(),
            SUPPORTED_ENGINE_VERSIONS[1].to_string(),
        );
        assert_eq!(
            versions(status(data.path(), "engine.exe")),
            (pinned.clone(), Some(older.clone()))
        );
        assert_eq!(
            versions(rollback(data.path(), "engine.exe").expect("rollback")),
            (older, Some(pinned))
        );
    }

    #[test]
    fn rollback_needs_a_complete_supported_earlier_engine() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            rollback(data.path(), "engine.exe"),
            Err(InstallError::NoRollback)
        );
        unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe").expect("v1");
        assert_eq!(
            rollback(data.path(), "engine.exe"),
            Err(InstallError::NoRollback)
        );
        let root = engine_root(data.path());
        std::fs::create_dir_all(root.join("1.0.0_aaaaaaaaaaaa")).expect("old dir");
        std::fs::write(root.join("1.0.0_aaaaaaaaaaaa/engine.exe"), b"old").expect("old exe");
        std::fs::write(root.join(PREVIOUS_POINTER), "1.0.0_aaaaaaaaaaaa").expect("pointer");
        assert_eq!(
            rollback(data.path(), "engine.exe"),
            Err(InstallError::NoRollback)
        );
        std::fs::write(root.join(PREVIOUS_POINTER), "../escape").expect("pointer");
        assert_eq!(
            rollback(data.path(), "engine.exe"),
            Err(InstallError::NoRollback)
        );
    }

    #[test]
    fn an_install_from_before_the_pointer_is_found_and_kept_as_previous() {
        let data = tempfile::tempdir().expect("tempdir");
        let legacy = engine_root(data.path()).join(ENGINE_VERSION);
        std::fs::create_dir_all(&legacy).expect("legacy");
        std::fs::write(legacy.join("engine.exe"), b"legacy").expect("exe");
        assert_eq!(active_dir(data.path()), Some(legacy.clone()));
        let new = unpack(
            &zip_of(&[("engine.exe", b"new")]),
            data.path(),
            "engine.exe",
        )
        .expect("new");
        assert_eq!(active_dir(data.path()), Some(new));
        assert_eq!(rollback_target(data.path(), "engine.exe"), Some(legacy));
    }

    #[test]
    fn an_active_pointer_to_an_unsupported_version_counts_as_not_installed() {
        let data = tempfile::tempdir().expect("tempdir");
        let root = engine_root(data.path());
        std::fs::create_dir_all(root.join("1.0.0_aaaaaaaaaaaa")).expect("dir");
        std::fs::write(root.join("1.0.0_aaaaaaaaaaaa/engine.exe"), b"old").expect("exe");
        std::fs::write(root.join(ACTIVE_POINTER), "1.0.0_aaaaaaaaaaaa").expect("pointer");
        assert_eq!(active_dir(data.path()), None);
    }

    #[test]
    fn leftovers_of_an_interrupted_install_are_cleaned() {
        let data = tempfile::tempdir().expect("tempdir");
        let installed =
            unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe").expect("v1");
        let root = engine_root(data.path());
        std::fs::write(part_path(data.path()), b"half a zip").expect("part");
        std::fs::create_dir_all(root.join(".staging-x/sub")).expect("staging");
        std::fs::write(root.join(".active-x"), b"tmp").expect("tmp pointer");
        clean_leftovers(data.path());
        assert!(
            leftovers(data.path()).is_empty(),
            "{:?}",
            leftovers(data.path())
        );
        assert_eq!(active_dir(data.path()), Some(installed));
    }

    /// `InstallGuard` is process-wide, so every test that can take it holds this first; parallel
    /// tests would otherwise see each other's install as `Busy`.
    static INSTALL_SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn only_one_install_runs_at_a_time() {
        let _serial = INSTALL_SERIAL.lock();
        let guard = InstallGuard::acquire().expect("first");
        assert!(matches!(InstallGuard::acquire(), Err(InstallError::Busy)));
        drop(guard);
        assert!(InstallGuard::acquire().is_ok());
    }

    #[test]
    fn rollback_and_remove_all_refuse_when_install_guard_is_held() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        let v1 = unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe").expect("v1");
        let v2 = unpack(&zip_of(&[("engine.exe", b"v2")]), data.path(), "engine.exe").expect("v2");

        // While an install holds InstallGuard (e.g. inside activate()/prune()), neither rollback()
        // nor remove_all() may swap pointers or delete the active directory.
        let guard = InstallGuard::acquire().expect("guard");
        assert_eq!(rollback(data.path(), "engine.exe"), Err(InstallError::Busy));
        assert_eq!(active_dir(data.path()), Some(v2.clone()));
        assert_eq!(rollback_target(data.path(), "engine.exe"), Some(v1.clone()));

        assert_eq!(remove_all(data.path()), Err(InstallError::Busy));
        assert!(v2.exists() && v1.exists());
        assert!(!data.path().join(REMOVED_MARKER).exists());
        drop(guard);

        // Once the guard is released, both operations proceed and keep active_dir valid.
        rollback(data.path(), "engine.exe").expect("rollback after drop");
        assert_eq!(active_dir(data.path()), Some(v1.clone()));
        assert!(v1.exists() && v2.exists());

        remove_all(data.path()).expect("remove_all after drop");
        assert_eq!(active_dir(data.path()), None);
        assert!(data.path().join(REMOVED_MARKER).is_file());
    }

    /// A server that accepts, sends `head` and then neither sends more nor closes.
    async fn stalled_server(head: &'static [u8]) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/engine.zip", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            socket.write_all(head).await.expect("write");
            std::future::pending::<()>().await;
        });
        url
    }

    async fn fetch_stalled(head: &'static [u8]) -> reqwest::Result<bytes::Bytes> {
        let url = stalled_server(head).await;
        let client =
            http_client(Duration::from_secs(1), Duration::from_millis(300)).expect("client");
        let fetch = async {
            match client.get(&url).send().await {
                Ok(response) => response.bytes().await,
                Err(error) => Err(error),
            }
        };
        tokio::time::timeout(Duration::from_secs(10), fetch)
            .await
            .expect("a stalled server must not hang the download")
    }

    #[tokio::test]
    async fn a_download_stalled_mid_body_times_out() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789";
        let error = fetch_stalled(head).await.expect_err("stalled body");
        assert!(error.is_timeout(), "{error:?}");
    }

    #[tokio::test]
    async fn a_server_that_never_answers_times_out() {
        let error = fetch_stalled(b"").await.expect_err("no response");
        assert!(error.is_timeout(), "{error:?}");
    }

    #[test]
    fn a_fallback_notice_is_taken_once() {
        record_fallback("tab-fallback-test", "engine failed");
        assert_eq!(
            take_fallback("tab-fallback-test").map(|notice| notice.message),
            Some("engine failed".into())
        );
        assert_eq!(take_fallback("tab-fallback-test"), None);
    }

    /// A bundle resource dir holding `zip` as this platform's payload.
    fn bundle_root(zip: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root
            .path()
            .join("browser-engine")
            .join(platform_key().expect("test platform"));
        std::fs::create_dir_all(&dir).expect("payload dir");
        std::fs::write(dir.join("engine.zip"), zip).expect("zip");
        let record = serde_json::json!({
            "platform": platform_key().expect("test platform"),
            "version": ENGINE_VERSION,
            "url": "",
            "sha256": sha_of(zip),
            "size": zip.len(),
        });
        std::fs::write(
            dir.join("payload.json"),
            serde_json::to_vec(&record).expect("json"),
        )
        .expect("record");
        let resource_root = root.path().to_path_buf();
        (root, resource_root)
    }

    #[test]
    fn a_bundled_payload_installs_without_a_network_call() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        let zip = zip_of(&[("engine.exe", b"bin"), ("locales/en-US.pak", b"pak")]);
        let (_root, resources) = bundle_root(&zip);
        let dir = install_bundled(data.path(), &resources, "engine.exe")
            .expect("install")
            .expect("payload");
        assert_eq!(active_dir(data.path()), Some(dir.clone()));
        assert_eq!(dir, install_dir(data.path()));
        assert_eq!(dir_version(&dir), ENGINE_VERSION);
        assert!(dir.join(COMPLETE_MARKER).is_file());
        assert_eq!(
            std::fs::read(dir.join("locales/en-US.pak")).expect("pak"),
            b"pak"
        );
        assert!(
            leftovers(data.path()).is_empty(),
            "{:?}",
            leftovers(data.path())
        );
    }

    #[test]
    fn a_corrupt_or_stale_bundled_payload_is_refused_and_installs_nothing() {
        let _serial = INSTALL_SERIAL.lock();
        let zip = zip_of(&[("engine.exe", b"bin")]);
        // A payload whose bytes no longer match the signed manifest's sha256: the bundle was
        // tampered with after staging.
        let data = tempfile::tempdir().expect("tempdir");
        let (_root, resources) = bundle_root(&zip);
        let mut flipped = zip.clone();
        flipped[0] ^= 1;
        let dir = resources
            .join("browser-engine")
            .join(platform_key().expect("test platform"));
        std::fs::write(dir.join("engine.zip"), &flipped).expect("tampered zip");
        assert!(matches!(
            install_bundled(data.path(), &resources, "engine.exe"),
            Err(InstallError::ChecksumMismatch)
        ));
        assert_eq!(active_dir(data.path()), None);

        // A record for another version (a stale payload from an older bundle): not installed.
        let data = tempfile::tempdir().expect("tempdir");
        let (_root, resources) = bundle_root(&zip);
        let record = serde_json::json!({
            "platform": platform_key().expect("test platform"),
            "version": "156.2.0-ferryx.1",
            "url": "",
            "sha256": sha_of(&zip),
            "size": zip.len(),
        });
        std::fs::write(
            resources
                .join("browser-engine")
                .join(platform_key().expect("test platform"))
                .join("payload.json"),
            serde_json::to_vec(&record).expect("json"),
        )
        .expect("stale record");
        assert_eq!(
            install_bundled(data.path(), &resources, "engine.exe"),
            Ok(None)
        );
        assert_eq!(active_dir(data.path()), None);

        // A build without the payload (a dev bundle): nothing to install.
        let data = tempfile::tempdir().expect("tempdir");
        let resources = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            install_bundled(data.path(), resources.path(), "engine.exe"),
            Ok(None)
        );
    }

    #[test]
    fn a_removed_engine_stays_removed_until_an_explicit_install() {
        let _serial = INSTALL_SERIAL.lock();
        // Given: a fresh install (no engine, no marker) and a build carrying the bundled engine.
        let data = tempfile::tempdir().expect("tempdir");
        let (_root, resources) = bundle_root(&zip_of(&[("engine.exe", b"bin")]));
        let first = auto_install_bundled(data.path(), &resources, "engine.exe")
            .expect("first run")
            .expect("first run installs the bundled engine");
        assert_eq!(active_dir(data.path()), Some(first));

        // When the user removes it, the next run's auto-install leaves it removed.
        remove_all(data.path()).expect("remove");
        assert!(data.path().join(REMOVED_MARKER).is_file());
        assert_eq!(
            auto_install_bundled(data.path(), &resources, "engine.exe"),
            Ok(None)
        );
        assert_eq!(active_dir(data.path()), None);

        // Restore (the explicit bundled install) brings it back and clears the marker.
        let restored = install_bundled(data.path(), &resources, "engine.exe")
            .expect("restore")
            .expect("restored");
        assert_eq!(active_dir(data.path()), Some(restored));
        assert!(!data.path().join(REMOVED_MARKER).exists());

        // With the marker cleared, auto-install resumes: an engine lost some other way (not the
        // user's Remove) is reinstalled by the next run.
        std::fs::remove_dir_all(engine_root(data.path())).expect("engine lost");
        assert!(auto_install_bundled(data.path(), &resources, "engine.exe")
            .expect("auto")
            .is_some());
    }

    #[test]
    fn any_install_clears_the_removed_marker() {
        let _serial = INSTALL_SERIAL.lock();
        // Given: the user removed the engine.
        let data = tempfile::tempdir().expect("tempdir");
        remove_all(data.path()).expect("remove");
        // When: an explicit install (the on-demand path shares `install_archive`) succeeds.
        unpack(
            &zip_of(&[("engine.exe", b"bin")]),
            data.path(),
            "engine.exe",
        )
        .expect("install");
        // Then: the next run's auto-install is no longer held back.
        assert!(!data.path().join(REMOVED_MARKER).exists());
    }

    #[test]
    fn a_bundled_payload_never_replaces_an_active_engine() {
        let _serial = INSTALL_SERIAL.lock();
        let data = tempfile::tempdir().expect("tempdir");
        let installed = unpack(&zip_of(&[("engine.exe", b"v1")]), data.path(), "engine.exe")
            .expect("installed");
        let (_root, resources) = bundle_root(&zip_of(&[("engine.exe", b"v2")]));
        assert_eq!(
            install_bundled(data.path(), &resources, "engine.exe"),
            Ok(None)
        );
        assert_eq!(active_dir(data.path()), Some(installed));
    }

    #[cfg(unix)]
    #[test]
    fn unpack_keeps_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        writer
            .start_file(
                "engine",
                zip::write::SimpleFileOptions::default().unix_permissions(0o755),
            )
            .expect("start entry");
        writer.write_all(b"bin").expect("write entry");
        writer
            .start_file(
                "data.pak",
                zip::write::SimpleFileOptions::default().unix_permissions(0o644),
            )
            .expect("start entry");
        writer.write_all(b"pak").expect("write entry");
        writer.finish().expect("finish zip");
        let data = tempfile::tempdir().expect("tempdir");
        let dir = unpack(&out.into_inner(), data.path(), "engine").expect("unpack");
        let mode = |name: &str| {
            std::fs::metadata(dir.join(name))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("engine"), 0o755);
        assert_eq!(mode("data.pak"), 0o644);
    }

    #[test]
    fn unpack_buffered_handles_multi_chunk_payload_and_writes_complete_marker() {
        let large_payload: Vec<u8> = (0..(UNPACK_COPY_BUF_BYTES * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        let bytes = zip_of(&[
            ("engine.exe", b"bin"),
            ("resources/large.pak", &large_payload),
            ("locales/en-US.pak", b"locale-en"),
        ]);
        let data = tempfile::tempdir().expect("tempdir");
        let dir = unpack(&bytes, data.path(), "engine.exe").expect("unpack");
        assert!(dir.join(COMPLETE_MARKER).is_file());
        assert_eq!(
            std::fs::read(dir.join("resources/large.pak")).expect("read large"),
            large_payload
        );
        assert_eq!(
            std::fs::read(dir.join("locales/en-US.pak")).expect("read locale"),
            b"locale-en"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_engine_unpack_500_files() {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default();
        writer.start_file("engine.exe", opts).expect("exe");
        let big = vec![0xABu8; 4 * 1024 * 1024];
        writer.write_all(&big).expect("write exe");
        let small = vec![0x42u8; 16 * 1024];
        for i in 0..499usize {
            writer
                .start_file(format!("locales/pack-{i:04}.pak"), opts)
                .expect("pak");
            writer.write_all(&small).expect("write pak");
        }
        writer.finish().expect("finish zip");
        let archive_bytes = out.into_inner();

        let data = tempfile::tempdir().expect("tempdir");
        let staging = data.path().join("staging");
        let t0 = std::time::Instant::now();
        unpack_into(std::io::Cursor::new(&archive_bytes), &staging, "engine.exe").expect("unpack");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(staging.join(COMPLETE_MARKER).is_file());
        println!(
            "10WH_BENCH engine_install_unpack files=500 archive_bytes={} elapsed_ms={elapsed_ms:.2}",
            archive_bytes.len()
        );
    }
}
