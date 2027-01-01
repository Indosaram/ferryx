//! Hands a fetched attachment to the phone: open, save or share. Only files inside the mail
//! attachment cache are ever handed out.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::commands::MailCommandError;
use super::shell::{MailShell, ShellError};

/// Types a phone runs, installs or scripts when opened. They can still be saved or shared.
const BLOCKED_OPEN_EXTENSIONS: &[&str] = &[
    "apk",
    "apks",
    "xapk",
    "jar",
    "sh",
    "html",
    "htm",
    "xhtml",
    "shtml",
    "mht",
    "mhtml",
    "svg",
    "mobileconfig",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Handoff {
    Open,
    Save,
    Share,
}

/// `path` (an answer of the backend's `DownloadAttachment`) if it is a file in the cache.
pub fn cached(data_dir: &Path, path: &str) -> Result<PathBuf, MailCommandError> {
    let invalid = || MailCommandError::new("INVALID_ARGUMENT", "not a fetched mail attachment");
    let cache = ferryx_mail::host::attachment_cache_dir(data_dir)
        .canonicalize()
        .map_err(|_| invalid())?;
    let file = Path::new(path).canonicalize().map_err(|_| invalid())?;
    if file.starts_with(&cache) && file.is_file() {
        Ok(file)
    } else {
        Err(invalid())
    }
}

/// The sender's file name: the cache prefixes it with a 64-character digest.
pub fn display_name(file: &Path) -> String {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stripped = name
        .split_once('_')
        .filter(|(prefix, rest)| {
            prefix.len() == 64 && prefix.bytes().all(|b| b.is_ascii_hexdigit()) && !rest.is_empty()
        })
        .map(|(_, rest)| rest.to_string());
    match stripped.unwrap_or(name) {
        name if name.is_empty() || name.starts_with('.') => format!("attachment{name}"),
        name => name,
    }
}

fn refuse_dangerous(name: &str) -> Result<(), MailCommandError> {
    let extension = name
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace() || c.is_control())
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension {
        Some(extension) if BLOCKED_OPEN_EXTENSIONS.contains(&extension.as_str()) => {
            let mut error = MailCommandError::new(
                "MAIL_ATTACHMENT_BLOCKED",
                format!("Ferryx does not open .{extension} attachments directly"),
            );
            error.details = serde_json::json!({ "extension": extension, "saveInstead": true });
            Err(error)
        }
        _ => Ok(()),
    }
}

/// `Ok(false)`: the user dismissed the sheet.
pub(super) async fn hand_off(
    shell: Option<Arc<dyn MailShell>>,
    file: PathBuf,
    action: Handoff,
) -> Result<bool, MailCommandError> {
    let name = display_name(&file);
    if action == Handoff::Open {
        refuse_dangerous(&name)?;
    }
    let shell = shell.ok_or_else(|| {
        MailCommandError::new(
            "MAIL_UNSUPPORTED",
            "attachments are handed over only by the running app",
        )
    })?;
    platform_hand_off(shell.as_ref(), file, name, action).await
}

fn refused(ShellError::Refused { code, message }: ShellError) -> MailCommandError {
    match code.as_deref() {
        Some("ATTACHMENT_NO_APP") => MailCommandError::new(
            "MAIL_ATTACHMENT_NO_APP",
            "no app on this phone opens this attachment",
        ),
        // A build without attachment hand-off, in the shell's own words.
        Some("ATTACHMENT_UNSUPPORTED") => MailCommandError::new("MAIL_UNSUPPORTED", message),
        Some("ATTACHMENT_SAVE_UNSUPPORTED") => MailCommandError::new(
            "MAIL_UNSUPPORTED",
            "saving to Downloads needs Android 10; share the attachment instead",
        ),
        _ => MailCommandError::new("MAIL_STORAGE", message),
    }
}

/// iOS offers opening in another app, Save to Files and sharing from the one share sheet, which
/// shows the name of the file itself.
#[cfg(target_os = "ios")]
async fn platform_hand_off(
    shell: &dyn MailShell,
    file: PathBuf,
    name: String,
    action: Handoff,
) -> Result<bool, MailCommandError> {
    let failed = |error: std::io::Error| MailCommandError::new("MAIL_STORAGE", error.to_string());
    // A copy under the sender's name, removed when the sheet closes. Each hand-off has its own
    // directory: a second one, refused while a sheet is up, must not remove the first's file.
    static HANDOFFS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ferryx-attachment-{}-{}",
        std::process::id(),
        HANDOFFS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).map_err(failed)?;
    let staged = dir.join(&name);
    std::fs::copy(&file, &staged).map_err(failed)?;
    let outcome = shell
        .hand_off(staged.to_string_lossy().into_owned(), name, action)
        .await
        .map_err(refused);
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

#[cfg(not(target_os = "ios"))]
async fn platform_hand_off(
    shell: &dyn MailShell,
    file: PathBuf,
    name: String,
    action: Handoff,
) -> Result<bool, MailCommandError> {
    shell
        .hand_off(file.to_string_lossy().into_owned(), name, action)
        .await
        .map_err(refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_without_a_hand_off_is_unsupported_and_not_a_storage_failure() {
        let error = refused(ShellError::Refused {
            code: Some("ATTACHMENT_UNSUPPORTED".to_string()),
            message: "attachments are handed over only on iOS and Android".to_string(),
        });
        assert_eq!(error.code, "MAIL_UNSUPPORTED");
        assert_eq!(
            error.message,
            "attachments are handed over only on iOS and Android"
        );
    }

    #[test]
    fn only_files_in_the_attachment_cache_are_handed_out() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ferryx_mail::host::attachment_cache_dir(dir.path());
        std::fs::create_dir_all(&cache).unwrap();
        let inside = cache.join(format!("{}_report.pdf", "a".repeat(64)));
        std::fs::write(&inside, b"pdf").unwrap();
        let outside = ferryx_mail::host::db_path(dir.path());
        std::fs::write(&outside, b"db").unwrap();

        let file = cached(dir.path(), &inside.to_string_lossy()).expect("cached");
        assert_eq!(display_name(&file), "report.pdf");
        for bad in [
            outside.to_string_lossy().into_owned(),
            format!("{}/../mail.db", cache.display()),
            cache.to_string_lossy().into_owned(),
        ] {
            assert!(cached(dir.path(), &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn runnable_types_are_not_opened() {
        for name in ["app.APK", "invoice.pdf.html", "profile.mobileconfig. "] {
            let error = refuse_dangerous(name).expect_err(name);
            assert_eq!(error.code, "MAIL_ATTACHMENT_BLOCKED");
        }
        for name in ["report.pdf", "photo.jpg", "README"] {
            refuse_dangerous(name).expect(name);
        }
    }
}
