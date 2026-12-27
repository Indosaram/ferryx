//! What other apps hand to mail: shared files and `mailto:` links, waiting in app-private inbox
//! directories until a compose screen takes them.
//!
//! Android's `ShareReceiveActivity` and the iOS share extension write the entries; iOS links arrive
//! through [`plugin`]. Taking an entry reads it and removes it, so it opens exactly one draft.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use tauri::State;

use super::commands::{MailCommandError, MailHost};

pub const EVENT: &str = "ferryx-mail:inbound";
/// The largest total any provider accepts; the composer applies the account's own limit.
pub const MAX_TOTAL_BYTES: u64 = 25 * 1024 * 1024;
const MAX_FILES: usize = 10;
const MAX_TEXT_BYTES: u64 = 256 * 1024;
const MAILTO_MARKER: &str = ".mailto";
const MANIFEST: &str = "manifest.json";

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct InboundFile {
    pub filename: String,
    pub data: String,
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct InboundCompose {
    pub mailto: Option<String>,
    pub text: Option<String>,
    pub files: Vec<InboundFile>,
    /// Names of shared files left out because they exceed the size or count limit.
    pub refused: Vec<String>,
}

pub struct Inbox {
    pub root: PathBuf,
    /// The writer finishes an entry by adding `manifest.json`.
    pub needs_manifest: bool,
}

/// The oldest complete entry of `inboxes`, removed from disk. Blocking.
pub fn take_next(inboxes: &[Inbox], max_total: u64) -> io::Result<Option<InboundCompose>> {
    let mut entries = Vec::new();
    for inbox in inboxes {
        let children = match fs::read_dir(&inbox.root) {
            Ok(children) => children,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for child in children {
            let child = child?;
            if !child.file_type()?.is_dir()
                || (inbox.needs_manifest && !child.path().join(MANIFEST).is_file())
            {
                continue;
            }
            entries.push((
                child.metadata()?.modified()?,
                child.path(),
                inbox.needs_manifest,
            ));
        }
    }
    entries.sort();
    for (_, dir, has_manifest) in entries {
        let compose = read_entry(&dir, has_manifest, max_total)?;
        // Removed before it is returned: a draft must never be opened twice.
        fs::remove_dir_all(&dir)?;
        if compose != InboundCompose::default() {
            return Ok(Some(compose));
        }
    }
    Ok(None)
}

fn read_entry(dir: &Path, has_manifest: bool, max_total: u64) -> io::Result<InboundCompose> {
    let mut children = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|child| child.file_name());
    let mut compose = InboundCompose::default();
    let mut total = 0u64;
    for child in children {
        // Symlinks are not followed: only plain files the writer created are read.
        if !child.file_type()?.is_file() {
            continue;
        }
        let name = child.file_name().to_string_lossy().into_owned();
        let size = child.metadata()?.len();
        if has_manifest && name == MANIFEST {
            continue;
        }
        if name == MAILTO_MARKER {
            if size <= MAX_TEXT_BYTES {
                compose.mailto =
                    Some(String::from_utf8_lossy(&fs::read(child.path())?).into_owned());
            }
        } else if matches!(name.as_str(), "shared-text.txt" | "shared-url.txt")
            && size <= MAX_TEXT_BYTES
        {
            let part = String::from_utf8_lossy(&fs::read(child.path())?).into_owned();
            compose.text = Some(match compose.text.take() {
                Some(text) => format!("{text}\n{part}"),
                None => part,
            });
        } else if compose.files.len() >= MAX_FILES || total + size > max_total {
            compose.refused.push(name);
        } else {
            total += size;
            compose.files.push(InboundFile {
                data: STANDARD.encode(fs::read(child.path())?),
                filename: name,
            });
        }
    }
    Ok(compose)
}

/// Queues a `mailto:` link for the next compose screen. `false`: not a usable mail link.
pub fn store_mailto(root: &Path, url: &str) -> io::Result<bool> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let is_mailto = url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:"));
    if !is_mailto || url.len() as u64 > MAX_TEXT_BYTES {
        return Ok(false);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let dir = root.join(format!("{nanos}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(MAILTO_MARKER), url)?;
    Ok(true)
}

/// Links the app itself received (iOS).
#[cfg(any(target_os = "ios", test))]
const LINK_INBOX: &str = "mail-inbound";

#[cfg(target_os = "android")]
fn inboxes(data_dir: &Path) -> Vec<Inbox> {
    // `data_dir` is `noBackupFilesDir`; the share receiver writes into its sibling `filesDir`.
    data_dir
        .parent()
        .map(|app| Inbox {
            root: app.join("files/share-inbox"),
            needs_manifest: false,
        })
        .into_iter()
        .collect()
}

#[cfg(target_os = "ios")]
fn inboxes(data_dir: &Path) -> Vec<Inbox> {
    let mut inboxes = vec![Inbox {
        root: data_dir.join(LINK_INBOX),
        needs_manifest: false,
    }];
    inboxes.extend(app_group_dir().map(|group| Inbox {
        root: group.join("share-inbox"),
        needs_manifest: true,
    }));
    inboxes
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn inboxes(_data_dir: &Path) -> Vec<Inbox> {
    Vec::new()
}

#[cfg(target_os = "ios")]
fn app_group_dir() -> Option<PathBuf> {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    // SAFETY: documented NSFileManager and NSURL selectors with matching object types.
    unsafe {
        let class = AnyClass::get(c"NSFileManager")?;
        let manager: Option<Retained<AnyObject>> = objc2::msg_send![class, defaultManager];
        let group = NSString::from_str("group.com.ferryx.mobile");
        let url: Option<Retained<AnyObject>> = objc2::msg_send![
            &*manager?,
            containerURLForSecurityApplicationGroupIdentifier: &*group
        ];
        let path: Option<Retained<NSString>> = objc2::msg_send![&*url?, path];
        Some(PathBuf::from(path?.to_string()))
    }
}

#[tauri::command]
pub async fn cmd_mail_take_inbound(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<Option<InboundCompose>, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    tauri::async_runtime::spawn_blocking(
        move || -> Result<Option<InboundCompose>, MailCommandError> {
            let data_dir = host.data_dir()?;
            take_next(&inboxes(&data_dir), MAX_TOTAL_BYTES)
                .map_err(|error| MailCommandError::new("MAIL_STORAGE", error.to_string()))
        },
    )
    .await
    .map_err(|error| MailCommandError::new("MAIL_FAILED", format!("mail task: {error}")))?
}

/// Receives the URLs iOS opens the app with, at launch and while running.
pub fn plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("mail-inbound")
        .on_event(|_app, _event| {
            #[cfg(target_os = "ios")]
            if let tauri::RunEvent::Opened { urls } = _event {
                opened(_app, urls);
            }
        })
        .build()
}

#[cfg(target_os = "ios")]
fn opened<R: tauri::Runtime>(app: &tauri::AppHandle<R>, urls: &[tauri::Url]) {
    use tauri::{Emitter, Manager};

    let mut waiting = false;
    for url in urls {
        match url.scheme() {
            "mailto" => match app
                .state::<Arc<MailHost>>()
                .data_dir()
                .map_err(|error| error.message)
                .and_then(|dir| {
                    store_mailto(&dir.join(LINK_INBOX), url.as_str())
                        .map_err(|error| error.to_string())
                }) {
                Ok(stored) => waiting |= stored,
                Err(error) => eprintln!("mail link was not kept: {error}"),
            },
            // The share extension has already written its entry.
            "ferryx" if url.host_str() == Some("share") => waiting = true,
            _ => {}
        }
    }
    if waiting {
        if let Err(error) = app.emit(EVENT, ()) {
            eprintln!("mail link was not announced: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbox(root: &Path, needs_manifest: bool) -> Vec<Inbox> {
        vec![Inbox {
            root: root.to_path_buf(),
            needs_manifest,
        }]
    }

    fn entry(root: &Path, id: &str, files: &[(&str, &[u8])]) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            fs::write(dir.join(name), bytes).unwrap();
        }
    }

    #[test]
    fn a_share_is_taken_once_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        entry(
            dir.path(),
            "a",
            &[("photo.jpg", b"abc"), ("shared-text.txt", b"hello")],
        );
        let taken = take_next(&inbox(dir.path(), false), 10).unwrap().unwrap();
        assert_eq!(taken.text.as_deref(), Some("hello"));
        assert_eq!(
            taken.files,
            vec![InboundFile {
                filename: "photo.jpg".into(),
                data: "YWJj".into()
            }]
        );
        assert!(!dir.path().join("a").exists());
        assert_eq!(take_next(&inbox(dir.path(), false), 10).unwrap(), None);
    }

    #[test]
    fn an_oversized_file_is_refused_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        entry(
            dir.path(),
            "a",
            &[("big.bin", &[0; 11]), ("small.bin", b"ok")],
        );
        let taken = take_next(&inbox(dir.path(), false), 10).unwrap().unwrap();
        assert_eq!(taken.refused, vec!["big.bin".to_string()]);
        assert_eq!(taken.files.len(), 1);
    }

    #[test]
    fn an_unfinished_extension_share_waits_for_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        entry(dir.path(), "a", &[("photo.jpg", b"abc")]);
        assert_eq!(take_next(&inbox(dir.path(), true), 10).unwrap(), None);
        fs::write(dir.path().join("a").join(MANIFEST), b"{}").unwrap();
        let taken = take_next(&inbox(dir.path(), true), 10).unwrap().unwrap();
        assert_eq!(taken.files.len(), 1);
    }

    #[test]
    fn only_mailto_links_are_queued_with_their_fields() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(LINK_INBOX);
        let url = "MAILTO:a@example.com?cc=b@example.com&subject=Hi&body=Text";
        assert!(!store_mailto(&root, "https://example.com").unwrap());
        assert!(store_mailto(&root, url).unwrap());
        let taken = take_next(&inbox(&root, false), 10).unwrap().unwrap();
        assert_eq!(taken.mailto.as_deref(), Some(url));
    }
}
