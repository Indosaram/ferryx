//! The one place the mobile shell hands a file to the user, `share_text_file`, the supervisor
//! transcript's export route (the shell has no browser download handler):
//! - iOS stages the text as a file and opens the share sheet (Save to Files, AirDrop, Mail);
//! - Android opens the system save dialog (`ACTION_CREATE_DOCUMENT`) through
//!   `com.ferryx.mobile.TranscriptExportBridge` (`mobile/android-templates/TranscriptExportBridge.kt`,
//!   copied into the generated project by `mobile/scripts/init-android.mjs`) and writes the text to
//!   the document the user created.
//!
//! Resolves `true` only when the user completed a share or save; a dismissed sheet or a cancelled
//! dialog is `false`.
use std::path::{Path, PathBuf};

/// A plain file name: no path parts, no leading dot, short, ASCII-safe.
pub fn plain_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Writes `text` to `<dir>/<file_name>` for the share sheet. The directory is private to this
/// call; the caller removes it afterwards. A failed write leaves nothing behind.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub fn stage(dir: &Path, file_name: &str, text: &str) -> Result<PathBuf, String> {
    if !plain_file_name(file_name) {
        return Err("the export file name must be a plain file name".into());
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("the export file was not staged: {error}"))?;
    let path = dir.join(file_name);
    if let Err(error) = std::fs::write(&path, text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(format!("the export file was not staged: {error}"));
    }
    Ok(path)
}

#[cfg(target_os = "ios")]
pub(crate) fn present(
    window: &tauri::WebviewWindow,
    path: PathBuf,
) -> Result<tauri::async_runtime::Receiver<bool>, String> {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::MainThreadMarker;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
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
            let controller: &UIViewController =
                unsafe { &*(controller as *const UIViewController) };
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            let item: Retained<AnyObject> = unsafe { Retained::cast_unchecked(url) };
            let items = NSArray::from_retained_slice(&[item]);
            // SAFETY: the items are NSURLs, which UIActivityViewController accepts.
            let sheet = unsafe {
                UIActivityViewController::initWithActivityItems_applicationActivities(
                    main.alloc(),
                    &items,
                    None,
                )
            };
            // On iPad the sheet is a popover, which UIKit refuses to present without an anchor.
            if let (Some(popover), Some(view)) =
                (sheet.popoverPresentationController(), controller.view())
            {
                let bounds = view.bounds();
                popover.setSourceView(Some(&view));
                popover.setSourceRect(CGRect::new(
                    CGPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0),
                    CGSize::new(0.0, 0.0),
                ));
            }
            let done = sender.clone();
            let handler = RcBlock::new(
                move |_kind: *mut UIActivityType,
                      completed: Bool,
                      _items: *mut NSArray,
                      _error: *mut NSError| {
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
#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn share_text_file(
    window: tauri::WebviewWindow,
    file_name: String,
    text: String,
) -> Result<bool, String> {
    let dir = std::env::temp_dir().join(format!("ferryx-export-{}", std::process::id()));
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

#[cfg(not(any(target_os = "ios", target_os = "android")))]
async fn share_staged(_window: &tauri::WebviewWindow, _path: PathBuf) -> Result<bool, String> {
    Err("the share sheet is available only on iPhone and iPad".into())
}

/// The Kotlin bridge's refusal codes and what the user is told for each.
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
const ANDROID_EXPORT_FAILURES: [(&str, &str); 3] = [
    (
        "EXPORT_BUSY",
        "another export is already waiting for the save dialog",
    ),
    ("EXPORT_UNAVAILABLE", "the save dialog is not available"),
    (
        "EXPORT_WRITE_FAILED",
        "the transcript was not saved: the chosen file could not be written",
    ),
];

#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
fn android_export_failure(code: Option<&str>) -> String {
    ANDROID_EXPORT_FAILURES
        .iter()
        .find(|(known, _)| Some(*known) == code)
        .map_or("the transcript was not saved", |(_, message)| message)
        .to_string()
}

/// Opens the system save dialog for `file_name` and writes the text to the document the user
/// created. `true`: saved; `false`: the dialog was cancelled, nothing was written.
#[cfg(target_os = "android")]
#[tauri::command]
pub async fn share_text_file(file_name: String, text: String) -> Result<bool, String> {
    if !plain_file_name(&file_name) {
        return Err("the export file name must be a plain file name".into());
    }
    // The bridge blocks its thread until the dialog on the main thread settles.
    tauri::async_runtime::spawn_blocking(move || save_through_dialog(&file_name, &text))
        .await
        .map_err(|error| format!("the save dialog did not open: {error}"))?
}

#[cfg(target_os = "android")]
fn save_through_dialog(file_name: &str, text: &str) -> Result<bool, String> {
    call_bridge(
        "com.ferryx.mobile.TranscriptExportBridge",
        "saveText",
        file_name,
        text,
    )
    .map_err(|code| android_export_failure(code.as_deref()))
}

/// Calls the app's `@JvmStatic fun <method>(Context, String, String): Boolean` of `class`. A
/// refusal is the thrown exception's message; a bridge that cannot be reached is
/// `EXPORT_UNAVAILABLE`.
#[cfg(target_os = "android")]
pub(crate) fn call_bridge(
    class: &str,
    method: &str,
    first: &str,
    second: &str,
) -> Result<bool, Option<String>> {
    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::{JNIEnv, JavaVM};

    let unavailable = || Some("EXPORT_UNAVAILABLE".to_string());
    let context = ndk_context::android_context();
    // SAFETY: ndk-context hands out the process JavaVM and the application context global
    // reference that Tauri's activity registered; both outlive this call.
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) }.map_err(|_| unavailable())?;
    let app_context = unsafe { JObject::from_raw(context.context().cast()) };
    let mut guard = vm.attach_current_thread().map_err(|_| unavailable())?;
    let env: &mut JNIEnv = &mut guard;
    let outcome = (|| {
        // A native worker thread sees only the system class loader; app classes come from the
        // context's loader.
        let loader = env
            .call_method(
                &app_context,
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                &[],
            )?
            .l()?;
        let name = env.new_string(class)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        let first = env.new_string(first)?;
        let second = env.new_string(second)?;
        env.call_static_method(
            &JClass::from(class),
            method,
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Z",
            &[
                JValue::Object(&app_context),
                JValue::Object(&first),
                JValue::Object(&second),
            ],
        )?
        .z()
    })();
    match outcome {
        Ok(done) => Ok(done),
        Err(jni::errors::Error::JavaException) => {
            let Ok(throwable) = env.exception_occurred() else {
                return Err(None);
            };
            let _ = env.exception_clear();
            let code = env
                .call_method(&throwable, "getMessage", "()Ljava/lang/String;", &[])
                .and_then(|value| value.l())
                .ok()
                .filter(|object| !object.is_null())
                .and_then(|object| {
                    env.get_string(&JString::from(object))
                        .ok()
                        .map(String::from)
                });
            Err(code)
        }
        Err(_) => Err(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_staged_and_the_text_is_the_file() {
        let dir = tempdir();
        let path = stage(
            &dir,
            "supervisor-transcript.txt",
            "Owner prompt\nSupervisor reply\n",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Owner prompt\nSupervisor reply\n"
        );
        for bad in ["", "../x.txt", "a/b.txt", ".hidden", "a b.txt"] {
            assert!(stage(&dir, bad, "x").is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_android_refusal_code_is_one_the_kotlin_bridge_throws() {
        let bridge = include_str!("../../android-templates/TranscriptExportBridge.kt");
        assert!(bridge
            .contains("fun saveText(context: Context, fileName: String, text: String): Boolean"));
        for (code, message) in ANDROID_EXPORT_FAILURES {
            assert!(bridge.contains(&format!("\"{code}\"")), "{code}");
            assert_eq!(android_export_failure(Some(code)), message);
        }
        assert_eq!(
            android_export_failure(Some("SOMETHING_ELSE")),
            "the transcript was not saved"
        );
        assert_eq!(android_export_failure(None), "the transcript was not saved");
    }

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferryx-share-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }
}
