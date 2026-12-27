//! Immutable, generation-keyed copies of the daemon runtime outside the GUI install.
//!
//! The OS job of each daemon generation runs its own staged copy, never the GUI's executable, so
//! replacing, moving or deleting the app leaves every running daemon's binary untouched. A
//! generation key is `<version>-<first 8 hex of the executable's sha256>`: two builds that share a
//! version still get two keys. A staged generation is written once (temp dir, fsync, hash check,
//! atomic rename) and never overwritten.
//!
//! Layout under [`crate::daemon::server::daemon_runtime_root`]:
//! - macOS: `<root>/<key>/Ferryx Daemon.app`, a byte-for-byte `ditto` copy of the signed helper
//!   bundle the release ships either inside the desktop app
//!   (`<App>.app/Contents/Helpers/Ferryx Daemon.app`) or beside a bare `ferryx-cli`
//!   (`<install-dir>/Ferryx Daemon.app`). The staged copy must pass `codesign --verify --strict`
//!   and carry the same `TeamIdentifier` as the shipping app or CLI; nothing here builds or edits
//!   a bundle. Launching from `Ferryx Daemon.app` keeps macOS TCC grants keyed by bundle id
//!   (`com.ferryx.app.daemon`, `client_type = 0`) across upgrades. A legacy bare `ferryx-cli`
//!   without an adjacent `Ferryx Daemon.app` falls back to `<root>/<key>/ferryx` with a warning
//!   that its TCC identity is path-based.
//! - Linux: `<root>/<key>/ferryx` (source: the AppImage path when running from one).
//! - Windows: `<root>\\<key>\\ferryx-daemon.exe`.
//!
//! Next to the executable, every generation also carries a copy of the app's bundled mhc payload
//! (`<key>/mhc/<triple>`) and of its Bun and fap-drivers (`<key>/fap/<triple>`), so the staged
//! daemon never reaches back into the app install for them.

use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Directory name of the runtime root below the per-platform data directory.
pub const RUNTIME_DIR_NAME: &str = "daemon-runtime";
/// Name of the helper bundle under `<App>.app/Contents/Helpers` or beside `ferryx-cli`
/// (scripts/macos-daemon-helper.mjs).
pub const HELPER_BUNDLE_NAME: &str = "Ferryx Daemon.app";
/// Bundle identifier of `Ferryx Daemon.app` (shared by desktop and bare-CLI macOS installs so
/// macOS TCC attributes both to one bundle identity across upgrades).
pub const MACOS_DAEMON_BUNDLE_ID: &str = "com.ferryx.app.daemon";
/// Executable name inside the helper bundle's `Contents/MacOS`.
pub const HELPER_EXECUTABLE: &str = "ferryx";
/// Sibling CLI executable name used to locate the shipping signer beside a CLI daemon bundle.
#[cfg(any(target_os = "macos", feature = "test-support"))]
const CLI_FILE_NAME: &str = "ferryx-cli";
/// File inside every generation dir (outside any bundle) recording when it was staged, in unix
/// milliseconds; garbage collection keeps the newest generations by this value.
pub const STAGED_AT_FILE: &str = ".staged-at";
/// Generations that garbage collection always keeps, newest first.
pub const KEEP_NEWEST: usize = 2;
pub const TMP_MARKER: &str = ".tmp-";

pub const WINDOWS_DAEMON_FILE_NAME: &str = "ferryx-daemon.exe";
pub const LEGACY_WINDOWS_DAEMON_FILE_NAME: &str = "ferryx.exe";
#[cfg(windows)]
pub const DAEMON_FILE_NAME: &str = WINDOWS_DAEMON_FILE_NAME;
#[cfg(not(windows))]
pub const DAEMON_FILE_NAME: &str = "ferryx";

#[derive(Debug, thiserror::Error)]
pub enum RuntimeStageError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("the packaged daemon helper bundle is missing at {}", path.display())]
    HelperMissing { path: PathBuf },
    #[error("the staged daemon runtime at {} failed signature verification: {detail}", path.display())]
    SignatureInvalid { path: PathBuf, detail: String },
    #[error("the staged copy {} has sha256 {actual}, expected {expected}", path.display())]
    HashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("daemon runtime generation {key} already exists with different contents; it is never overwritten")]
    ExistingGenerationDiffers { key: String },
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> RuntimeStageError {
    let context = context.into();
    move |source| RuntimeStageError::Io { context, source }
}

/// A staged, immutable daemon runtime generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRuntime {
    pub key: String,
    pub executable: PathBuf,
}

/// What gets copied into a generation dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageSource {
    /// A single executable, staged as `<key>/<file_name>`.
    File {
        executable: PathBuf,
        file_name: String,
    },
    /// A signed macOS bundle, staged as `<key>/<bundle name>`; `executable` lies inside it and is
    /// what the generation key hashes.
    Bundle {
        bundle: PathBuf,
        executable: PathBuf,
    },
}

impl StageSource {
    pub fn is_bundle(&self) -> bool {
        matches!(self, Self::Bundle { .. })
    }

    pub fn hashed_executable(&self) -> &Path {
        match self {
            Self::File { executable, .. } | Self::Bundle { executable, .. } => executable,
        }
    }

    /// The staged executable's path relative to the generation dir.
    pub fn staged_executable_relative(&self) -> PathBuf {
        match self {
            Self::File { file_name, .. } => PathBuf::from(file_name),
            Self::Bundle { bundle, executable } => {
                let bundle_name = bundle
                    .file_name()
                    .unwrap_or_else(|| OsStr::new(HELPER_BUNDLE_NAME));
                let inside = executable.strip_prefix(bundle).unwrap_or(executable);
                Path::new(bundle_name).join(inside)
            }
        }
    }
}

/// `<version>-<first 8 hex digits of the executable's sha256>`.
pub fn generation_key(version: &str, exe_sha256: &[u8; 32]) -> String {
    let prefix: String = exe_sha256[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{version}-{prefix}")
}

/// `$FERRYX_DATA_DIR/daemon-runtime` when set (isolated QA), else `<platform base>/daemon-runtime`.
pub fn runtime_root_from(
    data_dir: Option<&OsStr>,
    platform_base: Option<PathBuf>,
) -> Option<PathBuf> {
    data_dir
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or(platform_base)
        .map(|base| base.join(RUNTIME_DIR_NAME))
}

/// The packaged helper bundle next to a macOS GUI executable
/// (`<App>.app/Contents/MacOS/ferryx` -> `<App>.app/Contents/Helpers/Ferryx Daemon.app`).
pub fn macos_helper_source(gui_executable: &Path) -> Result<StageSource, RuntimeStageError> {
    let contents = gui_executable
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new(""));
    let bundle = contents.join("Helpers").join(HELPER_BUNDLE_NAME);
    let executable = bundle
        .join("Contents")
        .join("MacOS")
        .join(HELPER_EXECUTABLE);
    if !executable.is_file() {
        return Err(RuntimeStageError::HelperMissing { path: bundle });
    }
    Ok(StageSource::Bundle { bundle, executable })
}

/// The packaged `Ferryx Daemon.app` wrapper sitting beside a bare macOS `ferryx-cli` binary
/// (`<dir>/ferryx-cli` -> `<dir>/Ferryx Daemon.app`), checking both the literal parent directory
/// and the symlink-resolved parent directory.
///
/// Returns `Ok(None)` when no `Ferryx Daemon.app` exists beside the CLI (older tarballs or loose
/// dev builds) so the caller can fall back to bare-executable staging while reporting path-based
/// TCC identity. If a `Ferryx Daemon.app` entry is present beside the CLI but incomplete (missing
/// `Contents/MacOS/ferryx` or `Contents/Info.plist`), fails closed with `HelperMissing`.
pub(crate) fn macos_adjacent_helper_source(
    cli_executable: &Path,
) -> Result<Option<StageSource>, RuntimeStageError> {
    let mut dirs = Vec::new();
    if let Some(parent) = cli_executable.parent() {
        dirs.push(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(cli_executable) {
        if let Some(parent) = canon
            .parent()
            .filter(|parent| !dirs.iter().any(|dir| dir == parent))
        {
            dirs.push(parent.to_path_buf());
        }
    }
    for dir in dirs {
        let bundle = dir.join(HELPER_BUNDLE_NAME);
        if bundle.symlink_metadata().is_err() {
            continue;
        }
        let executable = bundle
            .join("Contents")
            .join("MacOS")
            .join(HELPER_EXECUTABLE);
        let info_plist = bundle.join("Contents").join("Info.plist");
        if !executable.is_file() || !info_plist.is_file() {
            return Err(RuntimeStageError::HelperMissing { path: bundle });
        }
        return Ok(Some(StageSource::Bundle { bundle, executable }));
    }
    Ok(None)
}

/// The platform's stage source for the running GUI or CLI. Linux callers pass
/// `supervisor_linux::daemon_executable` (the AppImage path when running from one).
pub fn platform_source(source_exe: &Path) -> Result<StageSource, RuntimeStageError> {
    source_for_target(source_exe, cfg!(target_os = "macos"))
}

/// [`platform_source`] with the target spelled out, so both macOS branches are testable everywhere.
/// On macOS:
/// 1. An executable inside an app bundle stages that app's helper bundle (a missing helper is an
///    error, never a silent fallback to the GUI executable).
/// 2. A bare CLI with an adjacent `Ferryx Daemon.app` stages that wrapper bundle so launchd runs
///    the signed `.app` and macOS TCC keys grants by bundle id (`com.ferryx.app.daemon`).
/// 3. A bare CLI without an adjacent wrapper (older tarballs) falls back to staging the single
///    executable file, and callers log/report that its TCC identity is path-based.
pub fn source_for_target(source_exe: &Path, macos: bool) -> Result<StageSource, RuntimeStageError> {
    if macos {
        if inside_app_bundle(source_exe) {
            return macos_helper_source(source_exe);
        }
        if let Some(adjacent) = macos_adjacent_helper_source(source_exe)? {
            return Ok(adjacent);
        }
    }
    Ok(StageSource::File {
        executable: source_exe.to_path_buf(),
        file_name: DAEMON_FILE_NAME.to_string(),
    })
}

/// How macOS TCC attributes a staged daemon executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacosTccIdentity {
    /// Launched from `Ferryx Daemon.app` (`client_type = 0`, bundle id `com.ferryx.app.daemon`).
    Bundle { bundle_id: &'static str },
    /// Fallback bare executable without `Ferryx Daemon.app` (`client_type = 1`, path-based).
    PathBased { executable: PathBuf },
}

impl MacosTccIdentity {
    /// Label reported in `ServiceReport::tcc_identity` (`bundle:<id>` or `path-based`).
    pub fn report_label(&self) -> String {
        match self {
            Self::Bundle { bundle_id } => format!("bundle:{bundle_id}"),
            Self::PathBased { .. } => "path-based".to_string(),
        }
    }

    /// Warning emitted when macOS TCC falls back to a path-based executable.
    pub fn warning(&self) -> Option<String> {
        match self {
            Self::Bundle { .. } => None,
            Self::PathBased { .. } => Some(format!(
                "staged as a bare executable without {HELPER_BUNDLE_NAME}; \
                 macOS TCC identity is path-based and will reset on upgrades"
            )),
        }
    }
}

/// Classifies the macOS TCC identity of a staged daemon executable path.
pub fn macos_tcc_identity_for_staged_executable(executable: &Path) -> MacosTccIdentity {
    if inside_app_bundle(executable) {
        MacosTccIdentity::Bundle {
            bundle_id: MACOS_DAEMON_BUNDLE_ID,
        }
    } else {
        MacosTccIdentity::PathBased {
            executable: executable.to_path_buf(),
        }
    }
}

/// Predicts the macOS TCC identity that staging `source_exe` would produce, routing through
/// [`macos_tcc_identity_for_staged_executable`] so live and predicted reports share one classifier.
pub fn macos_tcc_identity_for_source_executable(
    source_exe: &Path,
) -> Result<MacosTccIdentity, RuntimeStageError> {
    let source = source_for_target(source_exe, true)?;
    Ok(macos_tcc_identity_for_staged_executable(
        source.hashed_executable(),
    ))
}

/// Resolves the staged daemon executable inside `<root>/<generation_key>`.
///
/// Rejects keys that are not a single normal path component so metadata read from `control.sock`
/// or `owner.json` cannot escape `root`. Checks the macOS helper bundle before a bare executable.
pub fn staged_executable_for_generation(root: &Path, generation_key: &str) -> Option<PathBuf> {
    let mut components = Path::new(generation_key).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => {}
        _ => return None,
    }
    let generation_dir = root.join(generation_key);
    let bundle = generation_dir
        .join(HELPER_BUNDLE_NAME)
        .join("Contents")
        .join("MacOS")
        .join(HELPER_EXECUTABLE);
    if bundle.is_file() {
        return Some(bundle);
    }
    let bare = generation_dir.join(DAEMON_FILE_NAME);
    if bare.is_file() {
        return Some(bare);
    }
    #[cfg(windows)]
    {
        let legacy = generation_dir.join(LEGACY_WINDOWS_DAEMON_FILE_NAME);
        if legacy.is_file() {
            return Some(legacy);
        }
    }
    None
}

/// Whether `executable` sits at `<X>.app/Contents/MacOS/<name>`.
fn inside_app_bundle(executable: &Path) -> bool {
    let Some(macos) = executable.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    macos.file_name() == Some(OsStr::new("MacOS"))
        && contents.file_name() == Some(OsStr::new("Contents"))
        && contents
            .parent()
            .is_some_and(|app| app.extension() == Some(OsStr::new("app")))
}

/// Stages the runtime for `source_exe` under `root` for this build's version. Blocking: async
/// callers go through [`stage_runtime_blocking`].
pub fn stage_runtime(root: &Path, source_exe: &Path) -> Result<StagedRuntime, RuntimeStageError> {
    let source = platform_source(source_exe)?;
    let staged =
        stage_from_with_signer(root, &source, env!("FERRYX_APP_VERSION"), Some(source_exe))?;
    #[cfg(target_os = "macos")]
    if let MacosTccIdentity::PathBased { executable } =
        macos_tcc_identity_for_staged_executable(&staged.executable)
    {
        tracing::warn!(
            source = %source_exe.display(),
            staged = %executable.display(),
            "macOS daemon staged as a bare executable without {HELPER_BUNDLE_NAME}; \
             TCC identity is path-based and will reset on upgrades. \
             Reinstall ferryx-cli from a darwin .tar.gz bundle to use {MACOS_DAEMON_BUNDLE_ID}."
        );
    }
    let generation = root.join(&staged.key);
    #[cfg(feature = "hub")]
    {
        // The running process is the app being staged (or a staged generation of it); an AppImage
        // `source_exe` sits outside its mounted image, so look next to the live executable first.
        let bundled_mhc = std::env::current_exe()
            .ok()
            .and_then(|exe| ferryx_hub::meta::supervisor::bundled_mhc_dir_near(&exe))
            .or_else(|| ferryx_hub::meta::supervisor::bundled_mhc_dir_near(source_exe));
        match bundled_mhc {
            Some(mhc) => {
                if let Err(error) = ensure_bundled_mhc(&generation, &mhc) {
                    tracing::warn!(%error, generation = %staged.key, "Could not stage the bundled mhc; hub turns from this daemon fall back to mhc on PATH");
                }
            }
            None => {
                tracing::info!(source = %source_exe.display(), "No bundled mhc next to the daemon source; hub turns use mhc on PATH");
            }
        }
    }
    #[cfg(feature = "hub")]
    {
        let bundled_fap = std::env::current_exe()
            .ok()
            .and_then(|exe| ferryx_hub::supervisor::fap_assets::bundled_fap_dir_near(&exe))
            .or_else(|| ferryx_hub::supervisor::fap_assets::bundled_fap_dir_near(source_exe));
        match bundled_fap {
            Some(fap) => {
                if let Err(error) = ensure_bundled_fap(&generation, &fap) {
                    tracing::warn!(%error, generation = %staged.key, "Could not stage the bundled Bun and fap-drivers; agent runs from this daemon are unavailable once the app is replaced");
                }
            }
            None => {
                tracing::info!(source = %source_exe.display(), "No bundled Bun and fap-drivers next to the daemon source");
            }
        }
    }
    #[cfg(not(any(feature = "hub", feature = "remote-desktop")))]
    let _ = &generation;
    #[cfg(feature = "remote-desktop")]
    stage_ffmpeg(&generation, source_exe, &staged.key);
    Ok(staged)
}

/// Dir inside a macOS/Linux generation holding the FFmpeg shared libraries a `remote-desktop`
/// build links. build.rs points the staged executable's rpath at it (`@executable_path/../../../
/// ffmpeg` from the staged helper bundle, `@executable_path/ffmpeg` from a staged bare CLI on
/// macOS, `$ORIGIN/ffmpeg` on Linux). Windows has no rpath: the DLLs go beside the staged
/// `ferryx-daemon.exe`.
#[cfg(feature = "remote-desktop")]
pub const FFMPEG_DIR: &str = "ffmpeg";

/// Whether `file_name` is one of FFmpeg's shared libraries on `target_os`
/// (`std::env::consts::OS` spelling). Windows install dirs hold many other DLLs, so the match is
/// on FFmpeg's own library names; versioned symlink names (`libavcodec.so.62`) match too.
#[cfg(feature = "remote-desktop")]
pub fn is_ffmpeg_library(file_name: &str, target_os: &str) -> bool {
    const STEMS: [&str; 8] = [
        "avcodec",
        "avformat",
        "avutil",
        "avdevice",
        "avfilter",
        "swscale",
        "swresample",
        "postproc",
    ];
    match target_os {
        "windows" => {
            let lower = file_name.to_ascii_lowercase();
            lower.ends_with(".dll")
                && STEMS.iter().any(|stem| {
                    lower
                        .strip_prefix(stem)
                        .is_some_and(|rest| rest.starts_with('-') || rest == ".dll")
                })
        }
        "macos" | "linux" => {
            let library = if target_os == "macos" {
                file_name.ends_with(".dylib")
            } else {
                file_name.contains(".so")
            };
            library
                && STEMS.iter().any(|stem| {
                    file_name
                        .strip_prefix("lib")
                        .and_then(|rest| rest.strip_prefix(stem))
                        .is_some_and(|rest| rest.starts_with('.'))
                })
        }
        _ => false,
    }
}

/// Where an install (or an already staged generation) keeps the FFmpeg libraries, relative to
/// the directory of `executable`: macOS app `Contents/Frameworks` (from `Contents/MacOS` or from
/// the helper's `Contents/Helpers/Ferryx Daemon.app/Contents/MacOS`), a staged helper's
/// `<key>/ffmpeg`, or a bare CLI / staged bare-CLI `<exe>/ffmpeg` (as laid out by `install.sh`
/// and Homebrew `libexec`); Linux deb/AppImage `usr/lib/Ferryx/ffmpeg` or `<exe>/ffmpeg`; Windows
/// the exe dir.
#[cfg(feature = "remote-desktop")]
pub fn ffmpeg_source_candidates(executable: &Path, target_os: &str) -> Vec<PathBuf> {
    let Some(exe_dir) = executable.parent() else {
        return Vec::new();
    };
    match target_os {
        "macos" => vec![
            exe_dir.join("../Frameworks"),
            exe_dir.join("../../../../Frameworks"),
            exe_dir.join("../../..").join(FFMPEG_DIR),
            exe_dir.join(FFMPEG_DIR),
        ],
        "linux" => vec![
            exe_dir.join("../lib/Ferryx").join(FFMPEG_DIR),
            exe_dir.join(FFMPEG_DIR),
        ],
        "windows" => vec![exe_dir.to_path_buf()],
        _ => Vec::new(),
    }
}

/// The FFmpeg libraries in `dir`, sorted; empty when there are none or `dir` is unreadable.
#[cfg(feature = "remote-desktop")]
pub fn ffmpeg_libraries_in(dir: &Path, target_os: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut libraries: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| is_ffmpeg_library(name, target_os))
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    libraries.sort();
    libraries
}

/// Copies the FFmpeg libraries into the generation so the staged daemon can load them after the
/// app moves or is replaced. Missing libraries are logged, not fatal: a development build links
/// the system FFmpeg.
#[cfg(feature = "remote-desktop")]
fn stage_ffmpeg(generation: &Path, source_exe: &Path, key: &str) {
    let mut executables = vec![source_exe.to_path_buf()];
    if let Ok(current) = std::env::current_exe() {
        executables.push(current);
    }
    stage_ffmpeg_for_os(generation, &executables, key, std::env::consts::OS);
}

#[cfg(feature = "remote-desktop")]
pub fn stage_ffmpeg_for_os(generation: &Path, executables: &[PathBuf], key: &str, os: &str) {
    // Also check canonicalized paths so a symlinked CLI (e.g. Homebrew `bin/ferryx-cli` ->
    // `../libexec/ferryx-cli`) finds the `ffmpeg/` directory beside its real executable.
    let mut expanded = Vec::with_capacity(executables.len() * 2);
    for exe in executables {
        if !expanded.contains(exe) {
            expanded.push(exe.clone());
        }
        if let Ok(canonical) = fs::canonicalize(exe) {
            if !expanded.contains(&canonical) {
                expanded.push(canonical);
            }
        }
    }
    let found = expanded
        .into_iter()
        .flat_map(|exe| ffmpeg_source_candidates(&exe, os))
        .map(|dir| ffmpeg_libraries_in(&dir, os))
        .find(|libraries| !libraries.is_empty());
    let Some(libraries) = found else {
        let source_label = executables
            .first()
            .map_or_else(|| "<none>".to_string(), |path| path.display().to_string());
        tracing::warn!(
            source = %source_label,
            "No bundled FFmpeg libraries next to the daemon source; the staged daemon relies on a system FFmpeg"
        );
        return;
    };
    if let Err(error) = ensure_ffmpeg(generation, &libraries, os) {
        tracing::error!(%error, generation = %key, "Could not stage the FFmpeg libraries; the staged daemon may fail to start");
    }
}

/// Places `libraries` where the staged executable loads them from: beside it on Windows,
/// `<generation>/ffmpeg` elsewhere (temp dir, then rename; an existing dir is kept).
#[cfg(feature = "remote-desktop")]
pub fn ensure_ffmpeg(
    generation: &Path,
    libraries: &[PathBuf],
    target_os: &str,
) -> Result<(), RuntimeStageError> {
    let copy = |source: &PathBuf, dir: &Path| -> Result<(), RuntimeStageError> {
        let Some(name) = source.file_name() else {
            return Ok(());
        };
        let target = dir.join(name);
        if target.is_file() {
            return Ok(());
        }
        fs::copy(source, &target)
            .map(|_| ())
            .map_err(io_error(format!(
                "copy {} to {}",
                source.display(),
                target.display()
            )))
    };
    if target_os == "windows" {
        for library in libraries {
            copy(library, generation)?;
        }
        return sync_dir(generation).map_err(io_error(format!("sync {}", generation.display())));
    }
    let destination = generation.join(FFMPEG_DIR);
    if !ffmpeg_libraries_in(&destination, target_os).is_empty() {
        return Ok(());
    }
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let tmp = generation.join(format!(
        "{FFMPEG_DIR}{TMP_MARKER}{}-{}",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = fs::create_dir_all(&tmp)
        .map_err(io_error(format!("create {}", tmp.display())))
        .and_then(|()| libraries.iter().try_for_each(|library| copy(library, &tmp)))
        .and_then(|()| sync_dir(&tmp).map_err(io_error(format!("sync {}", tmp.display()))))
        .and_then(|()| match fs::rename(&tmp, &destination) {
            Ok(()) => {
                sync_dir(generation).map_err(io_error(format!("sync {}", generation.display())))
            }
            // Another stager won the rename.
            Err(_) if !ffmpeg_libraries_in(&destination, target_os).is_empty() => Ok(()),
            Err(error) => Err(io_error(format!(
                "rename {} to {}",
                tmp.display(),
                destination.display()
            ))(error)),
        });
    if tmp.exists() {
        remove_tmp_dir(&tmp);
    }
    result
}

/// Copies this platform's bundled mhc payload (`<mhc>/<host triple>`: the mhc release folder and
/// the bun it needs) into `<generation>/mhc/<host triple>` unless it is already there, so the
/// staged daemon's hub keeps its mhc when the app is replaced. Files are hard-linked when the
/// generation shares a volume with the install (the payload is ~300 MB) and copied otherwise.
/// The copy lands complete (temp dir, then rename) and an existing one is never overwritten.
#[cfg(feature = "hub")]
pub fn ensure_bundled_mhc(generation: &Path, mhc: &Path) -> Result<(), RuntimeStageError> {
    ensure_bundled_payload(
        generation,
        mhc,
        ferryx_hub::meta::supervisor::BUNDLED_MHC_DIR,
        |dir| ferryx_hub::meta::supervisor::bundled_mhc_in(dir).is_some(),
    )
}

#[cfg(feature = "hub")]
/// [`ensure_bundled_mhc`] for the bundled Bun and fap-drivers (`<generation>/fap/<host triple>`).
pub fn ensure_bundled_fap(generation: &Path, fap: &Path) -> Result<(), RuntimeStageError> {
    ensure_bundled_payload(
        generation,
        fap,
        ferryx_hub::supervisor::fap_assets::BUNDLED_FAP_DIR,
        |dir| ferryx_hub::supervisor::fap_assets::fap_assets_in(dir).is_some(),
    )
}

#[cfg(feature = "hub")]
/// Stages `<payload>/<host triple>` as `<generation>/<name>/<host triple>`; `present` says whether
/// a payload dir already holds a whole runtime.
fn ensure_bundled_payload(
    generation: &Path,
    payload: &Path,
    name: &str,
    present: fn(&Path) -> bool,
) -> Result<(), RuntimeStageError> {
    let triple = ferryx_hub::meta::supervisor::host_triple();
    let parent = generation.join(name);
    let destination = parent.join(triple);
    if present(&parent) {
        return Ok(());
    }
    fs::create_dir_all(&parent).map_err(io_error(format!("create {}", parent.display())))?;
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let tmp = parent.join(format!(
        "{triple}{TMP_MARKER}{}-{}",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = link_or_copy_tree(&payload.join(triple), &tmp)
        .and_then(|()| sync_dir(&tmp).map_err(io_error(format!("sync {}", tmp.display()))))
        .and_then(|()| match fs::rename(&tmp, &destination) {
            Ok(()) => sync_dir(&parent).map_err(io_error(format!("sync {}", parent.display()))),
            // Another stager won the rename.
            Err(_) if present(&parent) => Ok(()),
            Err(error) => Err(io_error(format!(
                "rename {} to {}",
                tmp.display(),
                destination.display()
            ))(error)),
        });
    if tmp.exists() {
        remove_tmp_dir(&tmp);
    }
    result
}

/// Recursive copy that hard-links each file first and copies only when linking fails.
fn link_or_copy_tree(source: &Path, destination: &Path) -> Result<(), RuntimeStageError> {
    fs::create_dir_all(destination)
        .map_err(io_error(format!("create {}", destination.display())))?;
    for entry in fs::read_dir(source).map_err(io_error(format!("read {}", source.display())))? {
        let entry = entry.map_err(io_error(format!("read {}", source.display())))?;
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            link_or_copy_tree(&entry.path(), &target)?;
        } else if fs::hard_link(entry.path(), &target).is_err() {
            fs::copy(entry.path(), &target)
                .map_err(io_error(format!("copy {}", entry.path().display())))?;
        }
    }
    Ok(())
}

/// The key [`stage_runtime`] gives `source_exe`'s generation, without staging it. Blocking
/// (hashes the stage source).
pub fn source_generation_key(source_exe: &Path) -> Result<String, RuntimeStageError> {
    let source = platform_source(source_exe)?;
    Ok(generation_key(
        env!("FERRYX_APP_VERSION"),
        &sha256_file(source.hashed_executable())?,
    ))
}

/// [`stage_runtime`] on a blocking thread (`ferryx_foundation::blocking::run_blocking`).
pub async fn stage_runtime_blocking(
    root: PathBuf,
    source_exe: PathBuf,
) -> Result<StagedRuntime, ferryx_foundation::ipc_error::IpcError> {
    ferryx_foundation::blocking::run_blocking(move || {
        stage_runtime(&root, &source_exe).map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
}

/// Stages `source` as an immutable generation of `version` under `root`; reuses an existing
/// generation with the same hash and never overwrites one.
pub fn stage_from(
    root: &Path,
    source: &StageSource,
    version: &str,
) -> Result<StagedRuntime, RuntimeStageError> {
    stage_from_with_signer(root, source, version, None)
}

pub fn stage_from_with_signer(
    root: &Path,
    source: &StageSource,
    version: &str,
    invoking_exe: Option<&Path>,
) -> Result<StagedRuntime, RuntimeStageError> {
    let source_hash = sha256_file(source.hashed_executable())?;
    let key = generation_key(version, &source_hash);
    let relative = source.staged_executable_relative();
    let final_dir = root.join(&key);
    if final_dir.exists() {
        return reuse_existing(
            &final_dir,
            &key,
            &relative,
            &source_hash,
            source,
            invoking_exe,
        );
    }
    fs::create_dir_all(root).map_err(io_error(format!("create {}", root.display())))?;

    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let tmp_dir = root.join(format!(
        "{key}{TMP_MARKER}{}-{}",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = fill_tmp_dir(&tmp_dir, source, &relative, &source_hash, invoking_exe) {
        remove_tmp_dir(&tmp_dir);
        return Err(error);
    }
    match fs::rename(&tmp_dir, &final_dir) {
        Ok(()) => {
            sync_dir(root).map_err(io_error(format!("sync {}", root.display())))?;
            Ok(StagedRuntime {
                key,
                executable: final_dir.join(relative),
            })
        }
        // Another stager won the rename: its generation has the same key, so reuse it after the
        // same checks, and drop ours.
        Err(_) if final_dir.exists() => {
            remove_tmp_dir(&tmp_dir);
            reuse_existing(
                &final_dir,
                &key,
                &relative,
                &source_hash,
                source,
                invoking_exe,
            )
        }
        Err(error) => {
            remove_tmp_dir(&tmp_dir);
            Err(io_error(format!(
                "rename {} to {}",
                tmp_dir.display(),
                final_dir.display()
            ))(error))
        }
    }
}

fn reuse_existing(
    final_dir: &Path,
    key: &str,
    relative: &Path,
    source_hash: &[u8; 32],
    source: &StageSource,
    invoking_exe: Option<&Path>,
) -> Result<StagedRuntime, RuntimeStageError> {
    let executable = final_dir.join(relative);
    let executable = if executable.is_file() {
        executable
    } else if relative == Path::new(WINDOWS_DAEMON_FILE_NAME) {
        let legacy = final_dir.join(LEGACY_WINDOWS_DAEMON_FILE_NAME);
        if legacy.is_file() {
            legacy
        } else {
            executable
        }
    } else {
        executable
    };
    match sha256_file(&executable) {
        Ok(hash) if &hash == source_hash => {}
        _ => {
            return Err(RuntimeStageError::ExistingGenerationDiffers {
                key: key.to_string(),
            });
        }
    }
    if let StageSource::Bundle { bundle, .. } = source {
        let bundle_name = bundle
            .file_name()
            .unwrap_or_else(|| OsStr::new(HELPER_BUNDLE_NAME));
        verify_signature_with_signer(&final_dir.join(bundle_name), bundle, invoking_exe)?;
    }
    Ok(StagedRuntime {
        key: key.to_string(),
        executable,
    })
}

fn fill_tmp_dir(
    tmp_dir: &Path,
    source: &StageSource,
    relative: &Path,
    source_hash: &[u8; 32],
    invoking_exe: Option<&Path>,
) -> Result<(), RuntimeStageError> {
    fs::create_dir(tmp_dir).map_err(io_error(format!("create {}", tmp_dir.display())))?;
    let staged_executable = tmp_dir.join(relative);
    match source {
        StageSource::File { executable, .. } => {
            fs::copy(executable, &staged_executable).map_err(io_error(format!(
                "copy {} to {}",
                executable.display(),
                staged_executable.display()
            )))?;
        }
        StageSource::Bundle { bundle, .. } => {
            let bundle_name = bundle
                .file_name()
                .unwrap_or_else(|| OsStr::new(HELPER_BUNDLE_NAME));
            copy_bundle(bundle, &tmp_dir.join(bundle_name))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_executable, fs::Permissions::from_mode(0o755))
            .map_err(io_error(format!("chmod {}", staged_executable.display())))?;
    }
    // Windows FlushFileBuffers needs a handle opened for writing.
    fs::OpenOptions::new()
        .write(true)
        .open(&staged_executable)
        .and_then(|file| file.sync_all())
        .map_err(io_error(format!("sync {}", staged_executable.display())))?;

    let staged_hash = sha256_file(&staged_executable)?;
    if &staged_hash != source_hash {
        return Err(RuntimeStageError::HashMismatch {
            path: staged_executable,
            expected: hex(source_hash),
            actual: hex(&staged_hash),
        });
    }
    if let StageSource::Bundle { bundle, .. } = source {
        let bundle_name = bundle
            .file_name()
            .unwrap_or_else(|| OsStr::new(HELPER_BUNDLE_NAME));
        verify_signature_with_signer(&tmp_dir.join(bundle_name), bundle, invoking_exe)?;
    }

    let staged_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let marker = tmp_dir.join(STAGED_AT_FILE);
    fs::write(&marker, staged_at.to_string())
        .map_err(io_error(format!("write {}", marker.display())))?;
    if let Some(parent) = staged_executable.parent() {
        sync_dir(parent).map_err(io_error(format!("sync {}", parent.display())))?;
    }
    sync_dir(tmp_dir).map_err(io_error(format!("sync {}", tmp_dir.display())))
}

fn remove_tmp_dir(tmp_dir: &Path) {
    if let Err(error) = fs::remove_dir_all(tmp_dir) {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%error, path = %tmp_dir.display(), "Could not remove a daemon runtime staging dir");
        }
    }
}

/// Copies a bundle byte-for-byte, keeping extended attributes and the code signature.
#[cfg(target_os = "macos")]
fn copy_bundle(source: &Path, destination: &Path) -> Result<(), RuntimeStageError> {
    let output = std::process::Command::new("/usr/bin/ditto")
        .arg(source)
        .arg(destination)
        .output()
        .map_err(io_error("run ditto"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(RuntimeStageError::Io {
        context: format!("ditto {} {}", source.display(), destination.display()),
        source: io::Error::other(String::from_utf8_lossy(&output.stderr).trim().to_string()),
    })
}

/// Bundles are a macOS packaging form; elsewhere a plain recursive copy keeps the bytes.
#[cfg(not(target_os = "macos"))]
fn copy_bundle(source: &Path, destination: &Path) -> Result<(), RuntimeStageError> {
    fs::create_dir_all(destination)
        .map_err(io_error(format!("create {}", destination.display())))?;
    for entry in fs::read_dir(source).map_err(io_error(format!("read {}", source.display())))? {
        let entry = entry.map_err(io_error(format!("read {}", source.display())))?;
        let target = destination.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(io_error(format!("stat {}", entry.path().display())))?;
        if file_type.is_dir() {
            copy_bundle(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .map_err(io_error(format!("copy {}", entry.path().display())))?;
        }
    }
    Ok(())
}

/// `codesign --verify --strict` on a staged bundle, then the same-team check against the app that
/// ships `source_bundle` (`<App>.app/Contents/Helpers/<bundle>`); there is no fallback to the GUI
/// executable.
///
/// TCC keys the daemon's grants by bundle id plus a designated requirement. A Developer ID build's
/// requirement names the team, so every later build of the same team still satisfies it; an ad-hoc
/// build's requirement is its cdhash, which the next build never matches, so each upgrade loses
/// the grants and macOS records new rows. A strict verify alone admits ad-hoc code, hence the team
/// check.
#[cfg(target_os = "macos")]
#[cfg_attr(not(test), allow(dead_code))]
pub fn verify_signature(bundle: &Path, source_bundle: &Path) -> Result<(), RuntimeStageError> {
    verify_signature_with_signer(bundle, source_bundle, None)
}

#[cfg(target_os = "macos")]
fn verify_signature_with_signer(
    bundle: &Path,
    source_bundle: &Path,
    invoking_exe: Option<&Path>,
) -> Result<(), RuntimeStageError> {
    let output = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(bundle)
        .output()
        .map_err(io_error("run codesign"))?;
    if !output.status.success() {
        return Err(RuntimeStageError::SignatureInvalid {
            path: bundle.to_path_buf(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    verify_same_team_with_signer(bundle, source_bundle, invoking_exe, codesign_display)
}

/// The team half of [`verify_signature`], with `describe` (`codesign -dvv` in production) injected
/// so the wiring is testable everywhere.
#[cfg(any(target_os = "macos", feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code))]
pub fn verify_same_team(
    bundle: &Path,
    source_bundle: &Path,
    describe: impl Fn(&Path) -> Result<Option<String>, RuntimeStageError>,
) -> Result<(), RuntimeStageError> {
    verify_same_team_with_signer(bundle, source_bundle, None, describe)
}

#[cfg(any(target_os = "macos", feature = "test-support"))]
pub fn verify_same_team_with_signer(
    bundle: &Path,
    source_bundle: &Path,
    invoking_exe: Option<&Path>,
    describe: impl Fn(&Path) -> Result<Option<String>, RuntimeStageError>,
) -> Result<(), RuntimeStageError> {
    let Some(staged_display) = describe(bundle)? else {
        return Err(RuntimeStageError::SignatureInvalid {
            path: bundle.to_path_buf(),
            detail: "codesign -dvv failed on a verified bundle".into(),
        });
    };
    // A shipping app or CLI that cannot be found or described is treated as unsigned (a dev
    // build): it admits only an ad-hoc runtime, so a failed read can never let a foreign-team
    // daemon in.
    let signer_display = match shipping_signer(source_bundle, invoking_exe) {
        Some(signer) => describe(&signer)?,
        None => None,
    };
    let app_team = signer_display.as_deref().and_then(team_identifier);
    let staged_team = team_identifier(&staged_display);
    check_same_team(app_team, staged_team).map_err(|detail| RuntimeStageError::SignatureInvalid {
        path: bundle.to_path_buf(),
        detail,
    })
}

/// The shipping code object whose `TeamIdentifier` a staged helper bundle must match:
/// - Desktop layout (`<App>.app/Contents/Helpers/Ferryx Daemon.app`): the outer `<App>.app`.
/// - Bare-CLI layout (`<dir>/Ferryx Daemon.app` beside `ferryx-cli`): the invoking CLI binary (or
///   a sibling `<dir>/ferryx-cli`), so a Developer ID CLI only stages a same-team daemon bundle
///   and an ad-hoc dev/QA CLI only stages an ad-hoc daemon bundle.
#[cfg(any(target_os = "macos", feature = "test-support"))]
pub fn shipping_signer(source_bundle: &Path, invoking_exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(app) = shipping_app_bundle(source_bundle) {
        return Some(app.to_path_buf());
    }
    let bundle_dir = source_bundle.parent()?;
    if let Some(exe) = invoking_exe {
        if exe.parent() == Some(bundle_dir) && exe.is_file() {
            return Some(exe.to_path_buf());
        }
        if let Ok(canon_exe) = fs::canonicalize(exe) {
            let canon_bundle_dir = fs::canonicalize(bundle_dir).ok();
            let same_dir = canon_exe.parent() == Some(bundle_dir)
                || canon_bundle_dir
                    .as_deref()
                    .is_some_and(|dir| canon_exe.parent() == Some(dir));
            if same_dir && canon_exe.is_file() {
                return Some(canon_exe);
            }
        }
    }
    let sibling_cli = bundle_dir.join(CLI_FILE_NAME);
    sibling_cli.is_file().then_some(sibling_cli)
}

/// The app that ships a helper bundle laid out as [`macos_helper_source`] finds it
/// (`<App>.app/Contents/Helpers/<bundle>`), or `None` for any other layout.
#[cfg(any(target_os = "macos", feature = "test-support"))]
pub fn shipping_app_bundle(source_bundle: &Path) -> Option<&Path> {
    let helpers = source_bundle.parent()?;
    let contents = helpers.parent()?;
    let app = contents.parent()?;
    if helpers.file_name() != Some(OsStr::new("Helpers"))
        || contents.file_name() != Some(OsStr::new("Contents"))
        || app.extension() != Some(OsStr::new("app"))
    {
        return None;
    }
    Some(app)
}

/// `codesign -dvv` output (it writes to stderr), or `None` when `path` is not signed code.
#[cfg(target_os = "macos")]
pub fn codesign_display(path: &Path) -> Result<Option<String>, RuntimeStageError> {
    let output = std::process::Command::new("/usr/bin/codesign")
        .arg("-dvv")
        .arg(path)
        .output()
        .map_err(io_error("run codesign"))?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stderr).into_owned()))
}

/// Only macOS ships the runtime as a signed bundle; the hash check covers the other platforms.
#[cfg(not(target_os = "macos"))]
fn verify_signature_with_signer(
    _bundle: &Path,
    _source_bundle: &Path,
    _invoking_exe: Option<&Path>,
) -> Result<(), RuntimeStageError> {
    Ok(())
}

/// The `TeamIdentifier=` value of `codesign -dvv` output; `None` for ad-hoc code (`not set`).
#[cfg(any(target_os = "macos", feature = "test-support"))]
pub fn team_identifier(display: &str) -> Option<&str> {
    display
        .lines()
        .find_map(|line| line.trim().strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|team| !team.is_empty() && *team != "not set")
}

/// A staged runtime must carry the app's team: a Developer ID app never stages an ad-hoc or
/// foreign-team daemon, and only an ad-hoc (dev) app stages an ad-hoc one.
#[cfg(any(target_os = "macos", feature = "test-support"))]
pub fn check_same_team(app: Option<&str>, staged: Option<&str>) -> Result<(), String> {
    if app == staged {
        return Ok(());
    }
    let name = |team: Option<&str>| team.unwrap_or("none (ad-hoc)").to_string();
    Err(format!(
        "staged TeamIdentifier {} does not match the app's TeamIdentifier {}",
        name(staged),
        name(app)
    ))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    // Windows opens directories only with FILE_FLAG_BACKUP_SEMANTICS; NTFS journals the rename.
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

pub fn sha256_file(path: &Path) -> Result<[u8; 32], RuntimeStageError> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(io_error(format!("open {}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(io_error(format!("hash {}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What keeps a staged generation alive during garbage collection.
pub trait RuntimeUsage {
    /// Executable paths of every running process the caller can inspect.
    fn running_executables(&self) -> io::Result<Vec<PathBuf>>;
    /// Executable paths referenced by registered OS jobs (launchd plists, systemd units,
    /// scheduled tasks, including the legacy single job).
    fn registered_job_executables(&self) -> Vec<PathBuf>;
}

/// [`RuntimeUsage`] backed by the OS process table.
pub struct SystemRuntimeUsage {
    pub registered_job_executables: Vec<PathBuf>,
}

impl RuntimeUsage for SystemRuntimeUsage {
    fn running_executables(&self) -> io::Result<Vec<PathBuf>> {
        running_process_executables()
    }

    fn registered_job_executables(&self) -> Vec<PathBuf> {
        self.registered_job_executables.clone()
    }
}

/// Removes generation dirs that no running process executes from and no registered OS job
/// references, always keeping the newest [`KEEP_NEWEST`]. Returns the removed keys. When the
/// process table cannot be read nothing is removed: an unverifiable generation may be in use.
pub fn collect_garbage(
    root: &Path,
    usage: &dyn RuntimeUsage,
) -> Result<Vec<String>, RuntimeStageError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(format!("read {}", root.display()))(error)),
    };
    let mut generations = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error(format!("read {}", root.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // In-flight staging dirs belong to their stager.
        if name.contains(TMP_MARKER) || !entry.path().is_dir() {
            continue;
        }
        generations.push((staged_at(&entry.path()), name, entry.path()));
    }
    generations.sort_by_key(|generation| std::cmp::Reverse(generation.0));
    if generations.len() <= KEEP_NEWEST {
        return Ok(Vec::new());
    }

    let running = match usage.running_executables() {
        Ok(running) => running,
        Err(error) => {
            tracing::warn!(%error, "Cannot list running processes; keeping every daemon runtime generation");
            return Ok(Vec::new());
        }
    };
    let in_use: Vec<PathBuf> = running
        .iter()
        .chain(usage.registered_job_executables().iter())
        .map(|path| normalized(path))
        .collect();

    let mut removed = Vec::new();
    for (_, key, dir) in generations.into_iter().skip(KEEP_NEWEST) {
        let dir_normalized = normalized(&dir);
        if in_use.iter().any(|path| path.starts_with(&dir_normalized)) {
            continue;
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(key),
            Err(error) => {
                tracing::warn!(%error, generation = %key, "Could not remove an unused daemon runtime generation");
            }
        }
    }
    Ok(removed)
}

fn staged_at(dir: &Path) -> u128 {
    fs::read_to_string(dir.join(STAGED_AT_FILE))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// Canonical form for prefix comparison: resolves symlinks (`/var` -> `/private/var` on macOS,
/// 8.3 short names on Windows) and, on Windows, drops the verbatim prefix and case.
fn normalized(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        PathBuf::from(text.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

#[cfg(target_os = "macos")]
pub fn macos_process_executable(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    let pid = libc::pid_t::try_from(pid).ok()?;
    // PROC_PIDPATHINFO_MAXSIZE (4 * MAXPATHLEN).
    let mut buffer = vec![0u8; 4 * 1024];
    let capacity = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the buffer is writable for its full length, which is passed as the size.
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), capacity) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    buffer.truncate(len);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

#[cfg(target_os = "macos")]
fn running_process_executables() -> io::Result<Vec<PathBuf>> {
    // SAFETY: a null buffer with size 0 asks libproc only for the current process count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // Headroom for processes started between the two calls.
    let mut pids: Vec<libc::pid_t> = vec![0; count as usize + 64];
    let buffer_size = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: the buffer holds exactly `buffer_size` bytes of pid_t slots.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), buffer_size) };
    if listed <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(listed as usize);
    let mut executables = Vec::new();
    for pid in pids {
        // Exited since listing, or another user's process (which cannot run from our data dir).
        if let Some(path) = u32::try_from(pid).ok().and_then(macos_process_executable) {
            executables.push(path);
        }
    }
    Ok(executables)
}

#[cfg(target_os = "linux")]
fn running_process_executables() -> io::Result<Vec<PathBuf>> {
    let mut executables = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        // Exited since listing, or another user's process (which cannot run from our data dir).
        let Ok(target) = fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        let text = target.to_string_lossy();
        let text = text.strip_suffix(" (deleted)").unwrap_or(&text);
        executables.push(PathBuf::from(text));
    }
    Ok(executables)
}

#[cfg(windows)]
fn running_process_executables() -> io::Result<Vec<PathBuf>> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn K32EnumProcesses(process_ids: *mut u32, bytes: u32, bytes_needed: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    let mut pids = vec![0u32; 4096];
    loop {
        let bytes = (pids.len() * std::mem::size_of::<u32>()) as u32;
        let mut needed = 0u32;
        // SAFETY: the buffer holds `bytes` bytes of u32 slots; `needed` is a valid out pointer.
        if unsafe { K32EnumProcesses(pids.as_mut_ptr(), bytes, &mut needed) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // A full buffer may have truncated the list: grow and ask again.
        if needed < bytes {
            pids.truncate(needed as usize / std::mem::size_of::<u32>());
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    let mut executables = Vec::new();
    for pid in pids {
        // SAFETY: OpenProcess takes plain values; a null return is handled below.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        // Exited since listing, or a protected or other user's process.
        if handle.is_null() {
            continue;
        }
        let mut buffer = vec![0u16; 32 * 1024];
        let mut size = buffer.len() as u32;
        // SAFETY: `handle` is open; the buffer is writable for `size` UTF-16 units.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) };
        // SAFETY: `handle` came from OpenProcess above and is closed exactly once.
        unsafe { CloseHandle(handle) };
        if ok != 0 {
            executables.push(PathBuf::from(std::ffi::OsString::from_wide(
                &buffer[..size as usize],
            )));
        }
    }
    Ok(executables)
}

/// No portable process table elsewhere: report it, so garbage collection removes nothing.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn running_process_executables() -> io::Result<Vec<PathBuf>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process listing is not implemented on this platform",
    ))
}
