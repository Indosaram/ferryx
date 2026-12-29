//! Files attached in the chat of the supervisor's pane sessions, on the machine that holds the
//! supervisor. The app on this computer, the app on another computer and a paired phone all send
//! them the same way: a `supervisorPane` request of kind `fileStage` per file, before the message
//! that names them. Each file is staged with the ordinary pane chat's rules (a validated leaf
//! name, its size and type, owner-only modes) into a folder of that session only, and the message
//! names it by its local path, so the agent reads it from disk. An image no agent reads (HEIC,
//! TIFF, ...) is converted to PNG here when this computer can, and refused by its type otherwise.
//!
//! A file stays while a message that names it is open or its outcome is uncertain (an uncertain
//! one for at most the staging age). Once that message settled, the staging age sweep of the
//! ordinary pane chat removes it, as it removes a file staged and never sent. A client that
//! reloads takes back the files its draft still names and lets go of the rest at once. File names
//! and contents are never logged.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError};
use std::time::{Duration, SystemTime};

use ferryx_foundation::scoped_contracts::{AttachmentMediaType, ScopeErrorCode};
use ferryx_hub::supervisor::messages::{MessageState, Messages};
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub_proto::supervisor_chat::{
    MAX_PANE_FILES, MAX_PANE_FILE_BYTES, MAX_PANE_MESSAGE_BYTES,
};
use ferryx_reference_chat::reference_chat::files as staging;
use ferryx_reference_chat::reference_chat::{ReferenceFileReceipt, ReferenceFileStagePayload};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The folder, in the supervisor's home, that holds one folder per pane session.
const PANE_FILES_DIR: &str = "pane-files";
/// Inside a staged file's folder: it was named by a message, so it no longer counts against
/// what the composer may still attach.
const SENT_MARKER: &str = ".ferryx-sent";
/// Inside a staged file's folder: a digest of the client that staged it.
const CLIENT_MARKER: &str = ".ferryx-client";
/// Inside a staged file's folder: the receipt the client got, handed back after a reload.
const RECEIPT_FILE: &str = ".ferryx-receipt";
/// Inside a staged file's folder: the PNG the agent reads for an image it cannot read itself.
const CONVERTED_DIR: &str = ".ferryx-converted";
/// Inside a staged file's folder, one per uncertain message: when it was first seen uncertain.
const UNCERTAIN_PREFIX: &str = ".ferryx-uncertain-";

/// Every type a staged file may declare.
const MEDIA_TYPES: [AttachmentMediaType; 11] = [
    AttachmentMediaType::Png,
    AttachmentMediaType::Jpeg,
    AttachmentMediaType::Gif,
    AttachmentMediaType::Webp,
    AttachmentMediaType::Heic,
    AttachmentMediaType::Heif,
    AttachmentMediaType::Avif,
    AttachmentMediaType::Tiff,
    AttachmentMediaType::Bmp,
    AttachmentMediaType::Text,
    AttachmentMediaType::Pdf,
];

/// One lock per session folder: staging, holding and releasing in a session run one at a time,
/// so a bound is checked and taken in one step and a release never runs between a file being
/// held and its message being stored. Other sessions are never waited on.
static LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// A picture converted for the agent: its bytes and the extension that names their type.
#[derive(Debug)]
struct Converted {
    bytes: Vec<u8>,
    extension: &'static str,
}

/// The extensions a converted copy can carry.
const CONVERTED_EXTENSIONS: [&str; 2] = ["png", "jpg"];

/// Converts an image no agent reads to PNG, or to JPEG when the PNG is above the per-file limit,
/// where this computer has a decoder for it.
#[cfg(target_os = "macos")]
mod convert {
    use std::ffi::c_void;

    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSData, NSDictionary, NSMutableData, NSNumber, NSString};

    use super::Converted;

    pub const AVAILABLE: bool = true;

    type Ref = *const c_void;

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        static kCGImageSourceCreateThumbnailFromImageAlways: &'static NSString;
        static kCGImageSourceCreateThumbnailWithTransform: &'static NSString;
        static kCGImageSourceThumbnailMaxPixelSize: &'static NSString;
        static kCGImageDestinationLossyCompressionQuality: &'static NSString;
        fn CGImageSourceCreateWithData(data: &NSData, options: Ref) -> Ref;
        fn CGImageSourceCreateImageAtIndex(source: Ref, index: usize, options: Ref) -> Ref;
        fn CGImageSourceCreateThumbnailAtIndex(
            source: Ref,
            index: usize,
            options: &NSDictionary<NSString, AnyObject>,
        ) -> Ref;
        fn CGImageDestinationCreateWithData(
            data: &NSMutableData,
            kind: &NSString,
            count: usize,
            options: Ref,
        ) -> Ref;
        fn CGImageDestinationAddImage(
            destination: Ref,
            image: Ref,
            properties: &NSDictionary<NSString, AnyObject>,
        );
        fn CGImageDestinationFinalize(destination: Ref) -> bool;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGImageGetWidth(image: Ref) -> usize;
        fn CGImageGetHeight(image: Ref) -> usize;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: Ref);
    }

    /// A Core Foundation object returned by a Create call, released when dropped.
    struct Owned(Ref);

    impl Owned {
        fn new(object: Ref) -> Option<Self> {
            (!object.is_null()).then_some(Self(object))
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: UB category: FFI boundary UB.
            // Runtime invariant: `self.0` is a non-null object returned by a Create call, owned
            // by this value alone and released exactly once.
            unsafe { CFRelease(self.0) }
        }
    }

    /// The first picture of `bytes` as a viewer shows it: its EXIF orientation applied to its
    /// pixels, at its full size (C3-2). A phone photo is stored sideways with an orientation tag,
    /// and an agent reading the converted copy sees only the pixels.
    fn upright(bytes: &[u8]) -> Option<Owned> {
        let data = NSData::with_bytes(bytes);
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: `data` is live for the source's creation; the source and image are
        // owned by the guards; the option keys are ImageIO constants that live for the process
        // and map to NSNumbers, the type ImageIO reads for them.
        unsafe {
            let source = Owned::new(CGImageSourceCreateWithData(&data, std::ptr::null()))?;
            let stored = Owned::new(CGImageSourceCreateImageAtIndex(
                source.0,
                0,
                std::ptr::null(),
            ))?;
            let side = CGImageGetWidth(stored.0).max(CGImageGetHeight(stored.0));
            let yes = NSNumber::new_bool(true);
            let side = NSNumber::new_usize(side);
            let values: [&AnyObject; 3] = [&yes, &yes, &side];
            let options = NSDictionary::from_slices(
                &[
                    kCGImageSourceCreateThumbnailFromImageAlways,
                    kCGImageSourceCreateThumbnailWithTransform,
                    kCGImageSourceThumbnailMaxPixelSize,
                ],
                &values,
            );
            Owned::new(CGImageSourceCreateThumbnailAtIndex(source.0, 0, &options))
        }
    }

    /// `image` written as `kind` (a type identifier), with `quality` for a lossy type. The
    /// pixels are already upright, so no orientation tag is written.
    fn encode(image: &Owned, kind: &str, quality: Option<f64>) -> Option<Vec<u8>> {
        let out = NSMutableData::new();
        let quality = quality.map(NSNumber::new_f64);
        let properties = match &quality {
            Some(quality) => {
                let value: &AnyObject = quality;
                // SAFETY: UB category: FFI boundary UB.
                // Runtime invariant: `kCGImageDestinationLossyCompressionQuality` is an ImageIO
                // constant that lives for the process.
                NSDictionary::from_slices(
                    &[unsafe { kCGImageDestinationLossyCompressionQuality }],
                    &[value],
                )
            }
            None => NSDictionary::new(),
        };
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: `out`, `image` and `properties` are live for the calls; the
        // destination is owned by its guard.
        let written = unsafe {
            let destination = Owned::new(CGImageDestinationCreateWithData(
                &out,
                &NSString::from_str(kind),
                1,
                std::ptr::null(),
            ))?;
            CGImageDestinationAddImage(destination.0, image.0, &properties);
            CGImageDestinationFinalize(destination.0)
        };
        written.then(|| out.to_vec())
    }

    /// ImageIO decodes every still format the system knows (HEIC, HEIF, AVIF, TIFF, BMP, ...),
    /// as the clipboard paste path does (`ferryx-native-terminal-host` `clipboard_image.rs`).
    /// The smallest attempt comes back when none fits `max`; the caller refuses it as too large.
    pub fn to_readable(bytes: &[u8], max: u64) -> Option<Converted> {
        objc2::rc::autoreleasepool(|_| {
            let image = upright(bytes)?;
            let png = encode(&image, "public.png", None)?;
            if png.len() as u64 <= max {
                return Some(Converted {
                    bytes: png,
                    extension: "png",
                });
            }
            let mut smallest = None;
            for quality in [0.85, 0.7, 0.5, 0.35] {
                let converted = Converted {
                    bytes: encode(&image, "public.jpeg", Some(quality))?,
                    extension: "jpg",
                };
                if converted.bytes.len() as u64 <= max {
                    return Some(converted);
                }
                smallest = Some(converted);
            }
            smallest
        })
    }
}

/// No decoder ships for these types outside macOS: they are refused by name instead.
#[cfg(not(target_os = "macos"))]
mod convert {
    use super::Converted;

    pub const AVAILABLE: bool = false;

    pub fn to_readable(_bytes: &[u8], _max: u64) -> Option<Converted> {
        None
    }
}

/// The types this computer takes: what agents read, and what it converts for them.
fn accepted_types() -> Vec<AttachmentMediaType> {
    MEDIA_TYPES
        .into_iter()
        .filter(|kind| kind.agent_reads() || convert::AVAILABLE)
        .collect()
}

/// What a client may attach. The sessions answer carries it; a holder whose answer lacks it is
/// older and takes no files.
pub fn limits() -> Value {
    json!({
        "maxFiles": MAX_PANE_FILES,
        "maxFileBytes": MAX_PANE_FILE_BYTES,
        "maxMessageBytes": MAX_PANE_MESSAGE_BYTES,
        "mediaTypes": accepted_types(),
    })
}

fn root() -> PathBuf {
    ferryx_hub::supervisor_home::supervisor_home_in(
        &super::home_dir(),
        &super::hosted_bot_or_default(),
    )
    .join(PANE_FILES_DIR)
}

fn digest16(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The folder of one session: named by a digest, so a session name never becomes a path.
fn session_dir(root: &Path, session: &str) -> PathBuf {
    root.join(digest16(session))
}

fn base_of(root: &Path, session: &str) -> PathBuf {
    staging::reference_staging_base_dir(&session_dir(root, session))
}

fn lock_of(folder: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(locks.entry(folder.to_owned()).or_default())
}

/// Waits for the file lock of `session`: hold, store, and on failure give back, all under it.
pub async fn lock(session: &str) -> tokio::sync::OwnedMutexGuard<()> {
    lock_of(&digest16(session)).lock_owned().await
}

fn failure(code: ScopeErrorCode, message: impl Into<String>) -> RequestFailure {
    let name = serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "INVALID_REQUEST".to_owned());
    let mut failure = RequestFailure::new(&name, message);
    // A refusal is never mistaken for an unreachable holder, whose message would be held and sent
    // again: only an unknown failure keeps the table's 500.
    failure.status = match code {
        ScopeErrorCode::InvalidRequest => 400,
        ScopeErrorCode::Forbidden => 403,
        ScopeErrorCode::NotFound => 404,
        ScopeErrorCode::RequestConflict => 409,
        ScopeErrorCode::PayloadTooLarge => 413,
        _ => failure.status,
    };
    failure
}

fn too_large() -> RequestFailure {
    failure(
        ScopeErrorCode::PayloadTooLarge,
        format!(
            "a message takes up to {MAX_PANE_FILES} files of {} MB each",
            MAX_PANE_FILE_BYTES >> 20
        ),
    )
}

/// A type the agent cannot read and this computer cannot convert, named for the person.
fn unreadable(kind: AttachmentMediaType) -> RequestFailure {
    let mut failure = RequestFailure::new(
        "UNSUPPORTED_MEDIA_TYPE",
        format!(
            "{} images can't be read by the agent, and the supervisor's computer can't convert them; attach it as PNG or JPEG",
            kind.label()
        ),
    );
    failure.status = 415;
    failure
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, RequestFailure> {
    ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(work())
    })
    .await
    .map_err(|_| RequestFailure::new("INTERNAL", "the file work did not finish"))
}

/// Creates `dir` and its parents, closed to everyone but this user.
fn create_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [dir.parent(), Some(dir)].into_iter().flatten() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Writes `bytes` to a new file only this user reads.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

/// The staged-file folders under `base` (`<uuid>` directories only).
fn staged_dirs(base: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
        })
        .filter(|entry| std::fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// The bytes of the file a client uploaded (a converted copy is not counted).
fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| !entry.file_name().to_string_lossy().starts_with(".ferryx-"))
                .filter_map(|entry| std::fs::symlink_metadata(entry.path()).ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Files staged and not yet named by a message: their count and bytes.
fn unsent(base: &Path) -> (usize, u64) {
    staged_dirs(base)
        .iter()
        .filter(|dir| !dir.join(SENT_MARKER).exists())
        .fold((0, 0), |(count, bytes), dir| {
            (count + 1, bytes + dir_bytes(dir))
        })
}

fn converted_path(dir: &Path, name: &str, extension: &str) -> PathBuf {
    dir.join(CONVERTED_DIR).join(format!("{name}.{extension}"))
}

/// The converted copy of a staged file, when it has one.
fn converted_file(dir: &Path, name: &str) -> Option<PathBuf> {
    CONVERTED_EXTENSIONS
        .into_iter()
        .map(|extension| converted_path(dir, name, extension))
        .find(|path| path.is_file())
}

/// Why a file was not staged.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Scope(ScopeErrorCode),
    Unreadable(AttachmentMediaType),
}

fn stage_in(
    root: &Path,
    session: &str,
    client: &str,
    payload: &ReferenceFileStagePayload,
    ledger: Option<&Path>,
    convert: impl Fn(&[u8], u64) -> Option<Converted>,
    converts: bool,
) -> Result<ReferenceFileReceipt, Refused> {
    let readable = payload.media_type.agent_reads();
    if !readable && !converts {
        return Err(Refused::Unreadable(payload.media_type));
    }
    // A quoted mention ends at a double quote, so a name carrying one is refused.
    if payload.name.contains('"') {
        return Err(Refused::Scope(ScopeErrorCode::InvalidRequest));
    }
    let dir = session_dir(root, session);
    create_private(&dir).map_err(|_| Refused::Scope(staging::reference_staging_failure_code()))?;
    let base = staging::reference_staging_base_dir(&dir);
    staging::reference_prune_staging_root(&base, staging::reference_unreferenced_ttl_ms());
    let (files, bytes) = unsent(&base);
    if files + 1 > MAX_PANE_FILES
        || bytes.saturating_add(payload.size_bytes) > MAX_PANE_MESSAGE_BYTES
    {
        return Err(Refused::Scope(ScopeErrorCode::PayloadTooLarge));
    }
    let (receipt, _preview) =
        staging::stage_reference_payload_in(&staging::reference_host_id(), &dir, payload)
            .map_err(Refused::Scope)?;
    let staged = base.join(&receipt.receipt.attachment_id);
    // What the agent is given must fit the same per-file limit as an upload.
    let converted = if readable {
        None
    } else {
        let converted = std::fs::read(staged.join(&receipt.display_name))
            .ok()
            .and_then(|original| convert(&original, MAX_PANE_FILE_BYTES));
        match converted {
            Some(converted) if converted.bytes.len() as u64 > MAX_PANE_FILE_BYTES => {
                staging::reference_cancel_staged_file(&staged);
                return Err(Refused::Scope(ScopeErrorCode::PayloadTooLarge));
            }
            Some(converted) => Some(converted),
            None => {
                staging::reference_cancel_staged_file(&staged);
                return Err(Refused::Unreadable(payload.media_type));
            }
        }
    };
    let kept = (|| {
        if let Some(converted) = &converted {
            create_private(&staged.join(CONVERTED_DIR)).ok()?;
            let path = converted_path(&staged, &receipt.display_name, converted.extension);
            write_private(&path, &converted.bytes).ok()?;
        }
        let saved = serde_json::to_vec(&receipt).ok()?;
        write_private(&staged.join(RECEIPT_FILE), &saved).ok()?;
        write_private(&staged.join(CLIENT_MARKER), digest16(client).as_bytes()).ok()
    })();
    if kept.is_none() {
        staging::reference_cancel_staged_file(&staged);
        return Err(Refused::Scope(staging::reference_staging_failure_code()));
    }
    // The daemon's start sweeps every recorded base, so a file is removed after its age even when
    // this session never stages again.
    if let Some(ledger) = ledger {
        if staging::reference_record_staging_base(ledger, &base).is_err() {
            tracing::warn!(
                "supervisor pane files: a staging folder was not recorded for the sweep"
            );
        }
    }
    Ok(receipt)
}

fn answer(receipt: &ReferenceFileReceipt) -> Value {
    json!({
        "receipt": receipt.receipt,
        "displayName": receipt.display_name,
        "mentionText": receipt.mention_text,
    })
}

/// `fileStage`: stages one file for the next message of `session`, for `client`.
pub async fn stage(
    messages: &Messages,
    ledger: Option<PathBuf>,
    session: &str,
    client: &str,
    params: &Value,
) -> Result<Value, RequestFailure> {
    let payload: ReferenceFileStagePayload =
        serde_json::from_value(params.clone()).map_err(|_| {
            failure(
                ScopeErrorCode::InvalidRequest,
                "only images, text files and PDFs can be attached",
            )
        })?;
    if payload.size_bytes == 0 {
        return Err(failure(ScopeErrorCode::InvalidRequest, "the file is empty"));
    }
    if payload.size_bytes > MAX_PANE_FILE_BYTES
        || payload.content_base64.len() as u64 > MAX_PANE_FILE_BYTES.div_ceil(3) * 4 + 4
    {
        return Err(too_large());
    }
    let _files = lock(session).await;
    release_settled_in(messages, session_dir(&root(), session)).await;
    let (root, session, client) = (root(), session.to_owned(), client.to_owned());
    let staged = blocking(move || {
        stage_in(
            &root,
            &session,
            &client,
            &payload,
            ledger.as_deref(),
            convert::to_readable,
            convert::AVAILABLE,
        )
    })
    .await?;
    match staged {
        Ok(receipt) => Ok(answer(&receipt)),
        Err(Refused::Unreadable(kind)) => Err(unreadable(kind)),
        Err(Refused::Scope(ScopeErrorCode::PayloadTooLarge)) => Err(too_large()),
        Err(Refused::Scope(code @ ScopeErrorCode::InvalidRequest)) => Err(failure(
            code,
            "the file's name or contents are not accepted",
        )),
        Err(Refused::Scope(code)) => Err(failure(
            code,
            "the file could not be saved on the supervisor's computer",
        )),
    }
}

/// `fileRemove`: drops a staged file no message names yet.
pub async fn remove(session: &str, params: &Value) -> Result<Value, RequestFailure> {
    let id = params["attachmentId"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .ok_or_else(|| failure(ScopeErrorCode::InvalidRequest, "attachmentId is required"))?;
    let _files = lock(session).await;
    let dir = base_of(&root(), session).join(id.to_string());
    let removed = blocking(move || {
        if dir.join(SENT_MARKER).exists() {
            return Err(());
        }
        Ok(staging::reference_cancel_staged_file(&dir))
    })
    .await?;
    match removed {
        Ok(removed) => Ok(json!({ "removed": removed })),
        Err(()) => Err(failure(
            ScopeErrorCode::RequestConflict,
            "this file belongs to a message that was sent",
        )),
    }
}

fn keep_in(base: &Path, client: &str, keep: &HashSet<String>) -> Vec<Value> {
    let tag = digest16(client);
    let mut kept = Vec::new();
    for dir in staged_dirs(base) {
        if dir.join(SENT_MARKER).exists()
            || std::fs::read_to_string(dir.join(CLIENT_MARKER))
                .ok()
                .as_deref()
                != Some(tag.as_str())
        {
            continue;
        }
        let id = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let receipt = keep
            .contains(&id)
            .then(|| std::fs::read(dir.join(RECEIPT_FILE)).ok())
            .flatten()
            .and_then(|saved| serde_json::from_slice::<ReferenceFileReceipt>(&saved).ok());
        match receipt {
            Some(receipt) => kept.push(answer(&receipt)),
            None => {
                staging::reference_cancel_staged_file(&dir);
            }
        }
    }
    kept
}

/// `fileKeep`: a client that (re)loaded its composer names the staged files its draft still
/// names. Those come back as receipts; every other unsent file it staged in `session` goes now,
/// so it no longer counts against the bound. Another client's files are left alone.
pub async fn keep(session: &str, client: &str, params: &Value) -> Result<Value, RequestFailure> {
    let keep: HashSet<String> = params["keep"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_owned)
        .collect();
    let _files = lock(session).await;
    let (base, client) = (base_of(&root(), session), client.to_owned());
    let kept = blocking(move || keep_in(&base, &client, &keep)).await?;
    Ok(json!({ "files": kept }))
}

/// One staged file a message names: where its mention is, and the file's id and name as staged.
#[derive(Debug, PartialEq, Eq)]
struct Mention {
    start: usize,
    end: usize,
    relative: bool,
    id: String,
    name: String,
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

/// The id and staged name of `id<sep>name` (or `id<sep>.ferryx-converted<sep>name.png|jpg`).
fn id_and_name(word: &str) -> Option<(String, String)> {
    let (id, rest) = word.split_once(is_separator)?;
    uuid::Uuid::parse_str(id).ok()?;
    let name = match rest
        .strip_prefix(CONVERTED_DIR)
        .and_then(|rest| rest.strip_prefix(is_separator))
    {
        Some(converted) => CONVERTED_EXTENSIONS
            .into_iter()
            .find_map(|extension| converted.strip_suffix(&format!(".{extension}")))?,
        None => rest,
    };
    (staging::validate_reference_file_name(name).ok()? == name)
        .then(|| (id.to_owned(), name.to_owned()))
}

/// The word an unquoted mention at the start of `rest` names: up to the first whitespace, without
/// the punctuation that ends the sentence around it (`see @…/a.png, then`).
fn unquoted_word(rest: &str) -> &str {
    let word = &rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())];
    word.trim_end_matches([',', ';', ':', '!', '?', '.'])
}

/// The staged files `text` names: the composer's relative mentions and, for a message stored
/// before, the local paths of `base`, quoted or not.
fn mentions(base: &Path, text: &str) -> Vec<Mention> {
    let relative = format!("@{}/", staging::REFERENCE_STAGING_DIR_NAME);
    let local = base.display().to_string();
    let mut found = Vec::new();
    for (at, prefix) in text.match_indices(&relative) {
        let word = unquoted_word(&text[at + prefix.len()..]);
        if let Some((id, name)) = id_and_name(word) {
            found.push(Mention {
                start: at,
                end: at + prefix.len() + word.len(),
                relative: true,
                id,
                name,
            });
        }
    }
    for quoted in [false, true] {
        let prefix = if quoted {
            format!("@\"{local}")
        } else {
            format!("@{local}")
        };
        for (at, _) in text.match_indices(&prefix) {
            let rest = &text[at + prefix.len()..];
            let Some(rest) = rest.strip_prefix(is_separator) else {
                continue;
            };
            let (word, tail) = if quoted {
                let Some(close) = rest.find('"') else {
                    continue;
                };
                (&rest[..close], 1)
            } else {
                (unquoted_word(rest), 0)
            };
            if let Some((id, name)) = id_and_name(word) {
                let end = at + prefix.len() + 1 + word.len() + tail;
                found.push(Mention {
                    start: at,
                    end,
                    relative: false,
                    id,
                    name,
                });
            }
        }
    }
    found.sort_by_key(|mention| mention.start);
    found
}

/// The `detail` of a waiting message failed because the files it names are not on this computer:
/// they were staged on the computer the supervisor moved from. The UI and messenger replies word
/// it by this value.
pub use ferryx_hub::supervisor::messages::FILES_LEFT_BEHIND;

/// Whether `text`, waiting in `session`, names a staged file this computer does not have: by the
/// composer's relative mention, or by a local path of whichever computer stored the message.
fn names_missing_in(root: &Path, session: &str, text: &str) -> bool {
    let marker = staging::REFERENCE_STAGING_DIR_NAME;
    for (at, _) in text.match_indices(marker) {
        let Some(start) = text[..at].rfind('@') else {
            continue;
        };
        let quoted = text[start + 1..].starts_with('"');
        let tail = &text[start + 1 + usize::from(quoted)..];
        let token = if quoted {
            &tail[..tail.find('"').unwrap_or(tail.len())]
        } else {
            unquoted_word(tail)
        };
        let Some(offset) = token.find(marker) else {
            continue;
        };
        let after = &token[offset + marker.len()..];
        let Some((id, name)) = after.strip_prefix(is_separator).and_then(id_and_name) else {
            continue;
        };
        let path = if offset == 0 {
            base_of(root, session).join(id).join(name)
        } else {
            PathBuf::from(token)
        };
        if !path.is_file() {
            return true;
        }
    }
    false
}

/// At a hub start, before the route hands anything over: a waiting message that names files this
/// computer does not have (the supervisor moved, and staged files stay where they were staged) is
/// failed with [`FILES_LEFT_BEHIND`] instead of running without them.
pub async fn fail_left_behind(messages: &Messages) {
    let waiting = match messages.waiting().await {
        Ok(waiting) => waiting,
        Err(error) => {
            tracing::warn!(code = %error.code, "supervisor pane files: the waiting messages were not checked for their files");
            return;
        }
    };
    let root = root();
    let Ok(stranded) = blocking(move || {
        waiting
            .into_iter()
            .filter(|(_, session, text)| names_missing_in(&root, session, text))
            .map(|(request_id, _, _)| request_id)
            .collect::<Vec<_>>()
    })
    .await
    else {
        return;
    };
    for request_id in stranded {
        if let Err(error) = messages.fail_waiting(&request_id, FILES_LEFT_BEHIND).await {
            tracing::warn!(code = %error.code, "supervisor pane files: a message naming files left behind was not failed");
        }
    }
}

/// `@path`, quoted when the path holds whitespace (a Windows home such as `C:\Users\Jane Doe`):
/// an unquoted mention ends at the first space, and agents read `@"path"` as one path.
fn mention_of(path: &Path) -> String {
    let shown = path.display().to_string();
    if shown.chars().any(char::is_whitespace) {
        format!("@\"{shown}\"")
    } else {
        format!("@{shown}")
    }
}

fn agent_text_in(base: &Path, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for mention in mentions(base, text)
        .into_iter()
        .filter(|mention| mention.relative)
    {
        let dir = base.join(&mention.id);
        let path = converted_file(&dir, &mention.name).unwrap_or_else(|| dir.join(&mention.name));
        out.push_str(&text[last..mention.start]);
        out.push_str(&mention_of(&path));
        last = mention.end;
    }
    out.push_str(&text[last..]);
    out
}

/// The message as the agent reads it: each file staged for `session` named by its local path
/// (its PNG for an image it cannot read) instead of the composer's relative mention.
pub async fn agent_text(session: &str, text: &str) -> Result<String, RequestFailure> {
    let (base, text) = (base_of(&root(), session), text.to_owned());
    blocking(move || agent_text_in(&base, &text)).await
}

/// Whether `text` may name a staged file at all; a message that does not skips the file lock.
pub fn names_files(text: &str) -> bool {
    text.contains(staging::REFERENCE_STAGING_DIR_NAME)
}

/// Checks that every file `text` names is still on this computer, within the message bounds;
/// holds nothing.
fn check_named(base: &Path, named: &[(String, String)]) -> Result<Vec<PathBuf>, RequestFailure> {
    if named.len() > MAX_PANE_FILES {
        return Err(too_large());
    }
    let mut dirs = Vec::with_capacity(named.len());
    let mut bytes = 0_u64;
    for (id, name) in named {
        let dir = base.join(id);
        let file = std::fs::symlink_metadata(dir.join(name))
            .ok()
            .filter(|meta| meta.is_file());
        let Some(file) = file else {
            return Err(failure(
                ScopeErrorCode::NotFound,
                "a file in this message is no longer on the supervisor's computer; attach it again",
            ));
        };
        bytes = bytes.saturating_add(file.len());
        dirs.push(dir);
    }
    if bytes > MAX_PANE_MESSAGE_BYTES {
        return Err(too_large());
    }
    Ok(dirs)
}

/// Holds the files a NEW message names for it, refusing a message that names a file this
/// computer no longer has or more files than a message carries. A repeated request id holds
/// nothing again. Call under [`lock`] and keep it until the message is stored.
pub async fn hold(
    messages: &Messages,
    session: &str,
    request_id: &str,
    text: &str,
) -> Result<Held, RequestFailure> {
    let base = base_of(&root(), session);
    let mut named: Vec<(String, String)> = Vec::new();
    for mention in mentions(&base, text) {
        if !named.iter().any(|(id, _)| *id == mention.id) {
            named.push((mention.id, mention.name));
        }
    }
    if named.is_empty()
        || messages
            .message(request_id)
            .await
            .map_err(|error| RequestFailure::new(&error.code, error.message))?
            .is_some()
    {
        return Ok(Held { dirs: Vec::new() });
    }
    let request = request_id.to_owned();
    let held = blocking(move || {
        let dirs = check_named(&base, &named)?;
        for dir in &dirs {
            let marker = dir.join(staging::REFERENCE_STAGING_HELD_MARKER);
            let mut ids = std::fs::read_to_string(&marker).unwrap_or_default();
            if !ids.lines().any(|line| line == request) {
                ids.push_str(&request);
                ids.push('\n');
            }
            std::fs::write(&marker, ids)
                .and_then(|()| std::fs::write(dir.join(SENT_MARKER), []))
                .map_err(|_| {
                    failure(
                        ScopeErrorCode::Unsupported,
                        "a file of this message could not be kept on the supervisor's computer",
                    )
                })?;
        }
        Ok::<_, RequestFailure>(dirs)
    })
    .await??;
    Ok(Held { dirs: held })
}

/// The files one message holds.
#[must_use]
pub struct Held {
    dirs: Vec<PathBuf>,
}

impl Held {
    /// The message was not stored: its files go back to the composer's draft.
    pub async fn give_back(self, messages: &Messages, request_id: &str) {
        if self.dirs.is_empty() {
            return;
        }
        // A refusal after the row was written still leaves the message; its files stay held.
        if matches!(messages.message(request_id).await, Ok(Some(_)) | Err(_)) {
            return;
        }
        let request = request_id.to_owned();
        let dirs = self.dirs;
        let _ = blocking(move || {
            for dir in dirs {
                release(&dir, |id| id != request);
                // Still named by another message (an edit's old one), it stays sent.
                if !dir.join(staging::REFERENCE_STAGING_HELD_MARKER).exists() {
                    let _ = std::fs::remove_file(dir.join(SENT_MARKER));
                }
            }
        })
        .await;
    }
}

fn uncertain_marker(dir: &Path, request_id: &str) -> PathBuf {
    dir.join(format!("{UNCERTAIN_PREFIX}{}", digest16(request_id)))
}

/// Keeps the marker's ids for which `keep` holds; removes the marker when none is left.
fn release(dir: &Path, keep: impl Fn(&str) -> bool) {
    let marker = dir.join(staging::REFERENCE_STAGING_HELD_MARKER);
    let Ok(ids) = std::fs::read_to_string(&marker) else {
        return;
    };
    let (kept, gone): (Vec<&str>, Vec<&str>) = ids
        .lines()
        .filter(|id| !id.is_empty())
        .partition(|id| keep(id));
    for id in gone {
        let _ = std::fs::remove_file(uncertain_marker(dir, id));
    }
    let result = if kept.is_empty() {
        std::fs::remove_file(&marker)
    } else {
        std::fs::write(&marker, kept.join("\n") + "\n")
    };
    if result.is_err() {
        tracing::warn!("supervisor pane files: a sent file stays held");
    }
}

/// What a message in `state` does with its files.
#[derive(Debug, PartialEq, Eq)]
enum Keep {
    /// Open: the agent may still read them.
    Open,
    /// Its outcome is unknown: the turn may still run, so they stay for the staging age.
    Uncertain,
    /// Settled: they go to the age sweep.
    Release,
}

fn keep_for(state: MessageState) -> Keep {
    match state {
        MessageState::Uncertain => Keep::Uncertain,
        state if state.is_final() => Keep::Release,
        _ => Keep::Open,
    }
}

/// Whether an uncertain message has kept its files in `dir` for the staging age, counted from
/// when it was first seen uncertain (the first sweep after it became so marks it).
fn uncertain_expired(dir: &Path, request_id: &str, now: SystemTime, age: Duration) -> bool {
    let marker = uncertain_marker(dir, request_id);
    match std::fs::metadata(&marker).and_then(|meta| meta.modified()) {
        Ok(since) => now.duration_since(since).is_ok_and(|held| held >= age),
        Err(_) => {
            let _ = std::fs::write(&marker, []);
            false
        }
    }
}

/// Lets go of the files whose messages settled, in every session, one session lock at a time.
pub async fn sweep(messages: &Messages) {
    let root = root();
    let Ok(folders) = blocking(move || {
        std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    })
    .await
    else {
        return;
    };
    for folder in folders {
        let Some(name) = folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        let lock = lock_of(&name);
        let _files = lock.lock().await;
        release_settled_in(messages, folder).await;
    }
}

/// Lets go of the files of one session folder whose messages settled; the age sweep removes them
/// later. An uncertain message keeps its files for the staging age; a message that cannot be read
/// keeps them. Call under that session's lock.
async fn release_settled_in(messages: &Messages, folder: PathBuf) {
    let base = staging::reference_staging_base_dir(&folder);
    let Ok(markers) = blocking(move || {
        let mut found = Vec::new();
        for dir in staged_dirs(&base) {
            let marker = dir.join(staging::REFERENCE_STAGING_HELD_MARKER);
            if let Ok(ids) = std::fs::read_to_string(&marker) {
                let ids: Vec<String> = ids
                    .lines()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect();
                found.push((dir, ids));
            }
        }
        found
    })
    .await
    else {
        return;
    };
    let mut states = HashMap::new();
    for (_, ids) in &markers {
        for id in ids {
            if states.contains_key(id) {
                continue;
            }
            if let Ok(message) = messages.message(id).await {
                states.insert(
                    id.clone(),
                    message.map_or(Keep::Release, |m| keep_for(m.state)),
                );
            }
        }
    }
    let age = Duration::from_millis(staging::reference_unreferenced_ttl_ms());
    let _ = blocking(move || {
        let now = SystemTime::now();
        for (dir, ids) in markers {
            let gone: HashSet<&String> = ids
                .iter()
                .filter(|id| match states.get(*id) {
                    Some(Keep::Release) => true,
                    Some(Keep::Uncertain) => uncertain_expired(&dir, id, now, age),
                    Some(Keep::Open) | None => false,
                })
                .collect();
            if !gone.is_empty() {
                release(&dir, |id| !gone.iter().any(|gone| gone.as_str() == id));
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests;
