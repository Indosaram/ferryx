//! The one place the mobile shell hands a file to the user: `share_text_file` stages text as a
//! file and opens the iOS share sheet (Save to Files, AirDrop, Mail). The shell has no browser
//! download handler, so this is the supervisor transcript's export route on the iPhone.
//! Resolves `true` only when the user completed a share or save; a dismissed sheet is `false`.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

static NEXT_EXPORT_ID: AtomicU64 = AtomicU64::new(1);
const STALE_EXPORT_MAX_AGE: Duration = Duration::from_secs(600);

/// Returns a per-invocation staging directory so overlapping exports never share or delete
/// another open share sheet's file.
fn unique_export_dir() -> PathBuf {
    let seq = NEXT_EXPORT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("ferryx-export-{}-{seq}", std::process::id()))
}

/// Removes abandoned `ferryx-export-*` directories older than `max_age` so interrupted
/// sessions do not accumulate temp folders without touching any active share sheet.
fn prune_stale_export_dirs(root: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("ferryx-export-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).map_or(false, |age| age >= max_age) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A plain file name: no path parts, no leading dot, short, ASCII-safe.
pub fn plain_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Writes `text` to `<dir>/<file_name>` for the share sheet. The directory is private to this
/// call; the caller removes it afterwards. A failed write leaves nothing behind.
pub fn stage(dir: &Path, file_name: &str, text: &str) -> Result<PathBuf, String> {
    if !plain_file_name(file_name) {
        return Err("the export file name must be a plain file name".into());
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("the export file was not staged: {error}"))?;
    let path = dir.join(file_name);
    if let Err(error) = std::fs::write(&path, text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(format!("the export file was not staged: {error}"));
    }
    Ok(path)
}

#[cfg(target_os = "ios")]
fn present(window: &tauri::WebviewWindow, path: PathBuf) -> Result<tauri::async_runtime::Receiver<bool>, String> {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::MainThreadMarker;
    use objc2_foundation::{NSArray, NSError, NSString, NSURL};
    use objc2_ui_kit::{UIActivityType, UIActivityViewController, UIViewController};

    let (sender, receiver) = tauri::async_runtime::channel::<bool>(1);
    window
        .with_webview(move |webview| {
            // `with_webview` runs on the main thread.
            let Some(main) = MainThreadMarker::new() else {
                let _ = sender.try_send(false);
                return;
            };
            let controller = webview.view_controller();
            if controller.is_null() {
                let _ = sender.try_send(false);
                return;
            }
            // SAFETY: the pointer is the live UIViewController Tauri owns for this window.
            let controller: &UIViewController = unsafe { &*(controller as *const UIViewController) };
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            let item: Retained<AnyObject> = unsafe { Retained::cast_unchecked(url) };
            let items = NSArray::from_retained_slice(&[item]);
            // SAFETY: the items are NSURLs, which UIActivityViewController accepts.
            let sheet = unsafe {
                UIActivityViewController::initWithActivityItems_applicationActivities(main.alloc(), &items, None)
            };
            let done = sender.clone();
            let handler = RcBlock::new(
                move |_kind: *mut UIActivityType, completed: Bool, _items: *mut NSArray, _error: *mut NSError| {
                    let _ = done.try_send(completed.as_bool());
                },
            );
            // SAFETY: the block matches UIActivityViewControllerCompletionWithItemsHandler and is copied.
            unsafe { sheet.setCompletionWithItemsHandler(&*handler as *const _ as *mut _) };
            controller.presentViewController_animated_completion(&sheet, true, None);
        })
        .map_err(|error| format!("the share sheet did not open: {error}"))?;
    Ok(receiver)
}

/// Stages the text as a file and opens the share sheet over the app. `true`: shared or saved;
/// `false`: the sheet was dismissed, nothing was exported.
#[tauri::command]
pub async fn share_text_file(
    window: tauri::WebviewWindow,
    file_name: String,
    text: String,
) -> Result<bool, String> {
    prune_stale_export_dirs(&std::env::temp_dir(), STALE_EXPORT_MAX_AGE);
    let dir = unique_export_dir();
    let path = stage(&dir, &file_name, &text)?;
    let outcome = share_staged(&window, path).await;
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

#[cfg(target_os = "ios")]
async fn share_staged(window: &tauri::WebviewWindow, path: PathBuf) -> Result<bool, String> {
    let mut receiver = present(window, path)?;
    Ok(receiver.recv().await.unwrap_or(false))
}

#[cfg(not(target_os = "ios"))]
async fn share_staged(_window: &tauri::WebviewWindow, _path: PathBuf) -> Result<bool, String> {
    Err("the share sheet is available only on iPhone and iPad".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_staged_and_the_text_is_the_file() {
        let dir = tempdir();
        let path = stage(&dir, "supervisor-transcript.txt", "Owner prompt\nSupervisor reply\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Owner prompt\nSupervisor reply\n");
        for bad in ["", "../x.txt", "a/b.txt", ".hidden", "a b.txt"] {
            assert!(stage(&dir, bad, "x").is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_export_gets_its_own_staging_directory() {
        let first = unique_export_dir();
        let second = unique_export_dir();
        assert_ne!(first, second);
        let p1 = stage(&first, "transcript.txt", "one").unwrap();
        let p2 = stage(&second, "transcript.txt", "two").unwrap();
        std::fs::remove_dir_all(&first).unwrap();
        assert!(!p1.exists());
        assert_eq!(
            std::fs::read_to_string(&p2).ok().as_deref(),
            Some("two"),
            "removing one export's staging directory must leave concurrent exports intact"
        );
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn prune_stale_export_dirs_only_removes_expired_export_directories() {
        let sandbox = unique_export_dir();
        let stale = sandbox.join("ferryx-export-999-1");
        let unrelated = sandbox.join("other-dir");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        prune_stale_export_dirs(&sandbox, Duration::ZERO);
        assert!(!stale.exists(), "expired export dir must be pruned");
        assert!(unrelated.exists(), "unrelated directories must never be pruned");
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    fn tempdir() -> PathBuf {
        let dir = unique_export_dir();
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }
}
