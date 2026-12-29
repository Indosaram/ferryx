//! Files attached in the chat of the supervisor's pane sessions, on the machine that holds the
//! supervisor. The app on this computer, the app on another computer and a paired phone all send
//! them the same way: a `supervisorPane` request of kind `fileStage` per file, before the message
//! that names them. Each file is staged with the ordinary pane chat's rules (a validated leaf
//! name, its size and type, owner-only modes) into a folder of that session only, and the message
//! names it by its local path, so the agent reads it from disk.
//!
//! A file stays while a message that names it is open or its outcome is uncertain. Once that
//! message settled, the staging age sweep of the ordinary pane chat removes it, as it removes a
//! file staged and never sent. File names and contents are never logged.
use std::path::{Path, PathBuf};

use ferryx_foundation::scoped_contracts::ScopeErrorCode;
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

/// Serializes staging, holding and releasing, so a bound is checked and taken in one step and a
/// release never runs between a file being held and its message being stored.
static FILES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a client may attach. The sessions answer carries it; a holder whose answer lacks it is
/// older and takes no files.
pub fn limits() -> Value {
    json!({
        "maxFiles": MAX_PANE_FILES,
        "maxFileBytes": MAX_PANE_FILE_BYTES,
        "maxMessageBytes": MAX_PANE_MESSAGE_BYTES,
    })
}

fn root() -> PathBuf {
    ferryx_hub::supervisor_home::supervisor_home_in(&super::home_dir(), &super::hosted_bot_or_default())
        .join(PANE_FILES_DIR)
}

/// The folder of one session: named by a digest, so a session name never becomes a path.
fn session_dir(root: &Path, session: &str) -> PathBuf {
    let digest = Sha256::digest(session.as_bytes());
    let name: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    root.join(name)
}

fn base_of(root: &Path, session: &str) -> PathBuf {
    staging::reference_staging_base_dir(&session_dir(root, session))
}

fn failure(code: ScopeErrorCode, message: impl Into<String>) -> RequestFailure {
    let code = serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "INVALID_REQUEST".to_owned());
    RequestFailure::new(&code, message)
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
        .fold((0, 0), |(count, bytes), dir| (count + 1, bytes + dir_bytes(dir)))
}

fn stage_in(
    root: &Path,
    session: &str,
    payload: &ReferenceFileStagePayload,
    ledger: Option<&Path>,
) -> Result<ReferenceFileReceipt, ScopeErrorCode> {
    let dir = session_dir(root, session);
    create_private(&dir).map_err(|_| staging::reference_staging_failure_code())?;
    let base = staging::reference_staging_base_dir(&dir);
    staging::reference_prune_staging_root(&base, staging::reference_unreferenced_ttl_ms());
    let (files, bytes) = unsent(&base);
    if files + 1 > MAX_PANE_FILES || bytes.saturating_add(payload.size_bytes) > MAX_PANE_MESSAGE_BYTES {
        return Err(ScopeErrorCode::PayloadTooLarge);
    }
    let (receipt, _preview) =
        staging::stage_reference_file_with_preview_in(&staging::reference_host_id(), &dir, payload)?;
    // The daemon's start sweeps every recorded base, so a file is removed after its age even when
    // this session never stages again.
    if let Some(ledger) = ledger {
        if staging::reference_record_staging_base(ledger, &base).is_err() {
            tracing::warn!("supervisor pane files: a staging folder was not recorded for the sweep");
        }
    }
    Ok(receipt)
}

/// `fileStage`: stages one file for the next message of `session`.
pub async fn stage(
    messages: &Messages,
    ledger: Option<PathBuf>,
    session: &str,
    params: &Value,
) -> Result<Value, RequestFailure> {
    let payload: ReferenceFileStagePayload = serde_json::from_value(params.clone()).map_err(|_| {
        failure(
            ScopeErrorCode::InvalidRequest,
            "only PNG, JPEG and WebP images, text files and PDFs can be attached",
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
    let _files = FILES.lock().await;
    release_settled(messages).await;
    let (root, session) = (root(), session.to_owned());
    let staged =
        blocking(move || stage_in(&root, &session, &payload, ledger.as_deref())).await?;
    match staged {
        Ok(receipt) => Ok(json!({
            "receipt": receipt.receipt,
            "displayName": receipt.display_name,
            "mentionText": receipt.mention_text,
        })),
        Err(ScopeErrorCode::PayloadTooLarge) => Err(too_large()),
        Err(code @ ScopeErrorCode::InvalidRequest) => Err(failure(
            code,
            "the file's name or contents are not accepted",
        )),
        Err(code) => Err(failure(code, "the file could not be saved on the supervisor's computer")),
    }
}

/// `fileRemove`: drops a staged file no message names yet.
pub async fn remove(session: &str, params: &Value) -> Result<Value, RequestFailure> {
    let id = params["attachmentId"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .ok_or_else(|| failure(ScopeErrorCode::InvalidRequest, "attachmentId is required"))?;
    let _files = FILES.lock().await;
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

/// The message as the agent reads it: each file staged for `session` named by its local path
/// instead of the composer's relative mention. The same text always gives the same result, so a
/// repeated request stays the same message.
pub fn local_text(session: &str, text: &str) -> String {
    local_text_in(&base_of(&root(), session), text)
}

fn local_text_in(base: &Path, text: &str) -> String {
    let relative = format!("@{}/", staging::REFERENCE_STAGING_DIR_NAME);
    text.replace(&relative, &format!("@{}/", base.display()))
}

/// Whether `text` may name a staged file at all; a message that does not skips the file lock.
pub fn names_files(text: &str) -> bool {
    text.contains(staging::REFERENCE_STAGING_DIR_NAME)
}

/// The staged files of `base` that `text` names: `(id, name)` pairs, each once.
fn named_in(base: &Path, text: &str) -> Vec<(String, String)> {
    let prefix = format!("@{}/", base.display());
    let mut named: Vec<(String, String)> = Vec::new();
    for (at, _) in text.match_indices(&prefix) {
        let rest = &text[at + prefix.len()..];
        let word = rest.split(char::is_whitespace).next().unwrap_or_default();
        let Some((id, name)) = word.split_once('/') else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_err() || named.iter().any(|(seen, _)| seen == id) {
            continue;
        }
        named.push((id.to_owned(), name.to_owned()));
    }
    named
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
    let named = named_in(&base, text);
    if named.is_empty()
        || messages
            .message(request_id)
            .await
            .map_err(|error| RequestFailure::new(&error.code, error.message))?
            .is_some()
    {
        return Ok(Held { dirs: Vec::new() });
    }
    if named.len() > MAX_PANE_FILES {
        return Err(too_large());
    }
    let request = request_id.to_owned();
    let held = blocking(move || {
        let mut dirs = Vec::with_capacity(named.len());
        let mut bytes = 0_u64;
        for (id, name) in named {
            let dir = base.join(&id);
            let file = staging::validate_reference_file_name(&name)
                .ok()
                .map(|name| dir.join(name))
                .and_then(|path| std::fs::symlink_metadata(path).ok())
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
        Ok(dirs)
    })
    .await??;
    Ok(Held { dirs: held })
}

/// Waits for the file lock: hold, store, and on failure give back, all under it.
pub async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    FILES.lock().await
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
                let _ = std::fs::remove_file(dir.join(SENT_MARKER));
            }
        })
        .await;
    }
}

/// Keeps the marker's ids for which `keep` holds; removes the marker when none is left.
fn release(dir: &Path, keep: impl Fn(&str) -> bool) {
    let marker = dir.join(staging::REFERENCE_STAGING_HELD_MARKER);
    let Ok(ids) = std::fs::read_to_string(&marker) else {
        return;
    };
    let kept: Vec<&str> = ids.lines().filter(|id| !id.is_empty() && keep(id)).collect();
    let result = if kept.is_empty() {
        std::fs::remove_file(&marker)
    } else {
        std::fs::write(&marker, kept.join("\n") + "\n")
    };
    if result.is_err() {
        tracing::warn!("supervisor pane files: a sent file stays held");
    }
}

/// Whether a message in `state` still needs its files: open, or its outcome unknown.
fn needs_files(state: MessageState) -> bool {
    !state.is_final() || state == MessageState::Uncertain
}

/// [`release_settled`] under the file lock.
pub async fn sweep(messages: &Messages) {
    let _files = FILES.lock().await;
    release_settled(messages).await;
}

/// Lets go of the files whose messages settled, in every session; the age sweep removes them
/// later. A message that cannot be read keeps its files.
async fn release_settled(messages: &Messages) {
    let root = root();
    let Ok(markers) = blocking(move || {
        let mut found = Vec::new();
        for session in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let base = staging::reference_staging_base_dir(&session.path());
            for dir in staged_dirs(&base) {
                let marker = dir.join(staging::REFERENCE_STAGING_HELD_MARKER);
                if let Ok(ids) = std::fs::read_to_string(&marker) {
                    let ids: Vec<String> = ids.lines().filter(|id| !id.is_empty()).map(str::to_owned).collect();
                    found.push((dir, ids));
                }
            }
        }
        found
    })
    .await
    else {
        return;
    };
    let mut settled = std::collections::HashSet::new();
    for (_, ids) in &markers {
        for id in ids {
            match messages.message(id).await {
                Ok(Some(message)) if needs_files(message.state) => {}
                Ok(_) => {
                    settled.insert(id.clone());
                }
                Err(_) => {}
            }
        }
    }
    if settled.is_empty() {
        return;
    }
    let _ = blocking(move || {
        for (dir, ids) in markers {
            if ids.iter().any(|id| settled.contains(id)) {
                release(&dir, |id| !settled.contains(id));
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use ferryx_foundation::scoped_contracts::AttachmentMediaType;

    fn payload(name: &str, bytes: &[u8]) -> ReferenceFileStagePayload {
        ReferenceFileStagePayload {
            name: name.to_owned(),
            media_type: AttachmentMediaType::Png,
            size_bytes: bytes.len() as u64,
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferryx-pane-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_session_folder_is_named_by_a_digest_never_by_the_session() {
        let root = Path::new("/r");
        let dir = session_dir(root, "../../etc");
        assert_eq!(dir.parent(), Some(root));
        assert_eq!(dir.file_name().unwrap().len(), 16);
        assert_ne!(session_dir(root, "a"), session_dir(root, "b"));
    }

    #[test]
    fn staging_keeps_the_name_as_a_leaf_inside_the_session_folder_and_bounds_the_count() {
        let root = temp();
        let receipt = stage_in(&root, "default", &payload("shot.png", b"PNG"), None).unwrap();
        let path = receipt.mention_text.trim_end().trim_start_matches('@').to_owned();
        assert!(path.starts_with(staging::REFERENCE_STAGING_DIR_NAME));
        assert!(path.ends_with("/shot.png"));
        assert!(session_dir(&root, "default").join(&path).is_file());
        assert_eq!(
            stage_in(&root, "default", &payload("../x.png", b"PNG"), None).unwrap_err(),
            ScopeErrorCode::InvalidRequest
        );
        for index in 1..MAX_PANE_FILES {
            stage_in(&root, "default", &payload(&format!("{index}.png"), b"PNG"), None).unwrap();
        }
        assert_eq!(
            stage_in(&root, "default", &payload("over.png", b"PNG"), None).unwrap_err(),
            ScopeErrorCode::PayloadTooLarge
        );
        // Another session has its own room.
        stage_in(&root, "owner-2", &payload("other.png", b"PNG"), None).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_sent_file_no_longer_counts_and_a_release_keeps_other_holders() {
        let root = temp();
        let receipt = stage_in(&root, "default", &payload("a.png", b"PNG"), None).unwrap();
        let base = base_of(&root, "default");
        assert_eq!(unsent(&base), (1, 3));
        let dir = base.join(&receipt.receipt.attachment_id);
        std::fs::write(dir.join(SENT_MARKER), []).unwrap();
        std::fs::write(dir.join(staging::REFERENCE_STAGING_HELD_MARKER), "req-1\nreq-2\n").unwrap();
        assert_eq!(unsent(&base), (0, 0));
        release(&dir, |id| id != "req-1");
        assert_eq!(
            std::fs::read_to_string(dir.join(staging::REFERENCE_STAGING_HELD_MARKER)).unwrap(),
            "req-2\n"
        );
        release(&dir, |_| false);
        assert!(!dir.join(staging::REFERENCE_STAGING_HELD_MARKER).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_composers_mention_becomes_the_local_path_once_and_stays_it() {
        let base = Path::new("/home/me/pane-files/abc/.ferryx-reference-chat-files");
        let id = uuid::Uuid::new_v4().to_string();
        let sent = format!("see @.ferryx-reference-chat-files/{id}/a.png please");
        let local = local_text_in(base, &sent);
        assert_eq!(local, format!("see @{}/{id}/a.png please", base.display()));
        assert_eq!(local_text_in(base, &local), local);
        assert_eq!(named_in(base, &local), vec![(id, "a.png".to_owned())]);
        assert!(names_files(&local));
        assert!(!names_files("plain text"));
    }

    #[test]
    fn named_files_are_read_only_from_this_sessions_folder() {
        let base = Path::new("/home/me/pane-files/abc/.ferryx-reference-chat-files");
        let id = uuid::Uuid::new_v4().to_string();
        let text = format!(
            "look @{}/{id}/a.png and @/elsewhere/.ferryx-reference-chat-files/{}/b.png twice @{}/{id}/a.png",
            base.display(),
            uuid::Uuid::new_v4(),
            base.display(),
        );
        assert_eq!(named_in(base, &text), vec![(id, "a.png".to_owned())]);
    }

    #[test]
    fn open_and_uncertain_messages_keep_their_files() {
        assert!(needs_files(MessageState::Accepted));
        assert!(needs_files(MessageState::Typed));
        assert!(needs_files(MessageState::Uncertain));
        assert!(!needs_files(MessageState::Finished));
        assert!(!needs_files(MessageState::Failed));
        assert!(!needs_files(MessageState::Cancelled));
    }
}
