//! `ferryx-cli mail import-maho`: bring a Maho Mail store into Ferryx once.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::daemon::protocol::{DaemonRequest, DaemonResponse};

pub const MAIL_USAGE: &str = "Usage: ferryx-cli mail import-maho [--from <app.mahomail.mail dir>]";

/// Maho Mail's data directory on this machine.
fn default_maho_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support/app.mahomail.mail"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("app.mahomail.mail"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .map(|dir| dir.join("app.mahomail.mail"))
    }
}

fn failure(code: &str, message: impl Into<String>) -> serde_json::Value {
    json!({ "ok": false, "code": code, "message": message.into() })
}

/// Decrypts `maho_mail.db` with its SQLCipher key into a fresh plain copy in a private directory.
fn export_plain_copy(maho_dir: &Path) -> Result<PathBuf, serde_json::Value> {
    let db = maho_dir.join("maho_mail.db");
    let key = std::fs::read_to_string(maho_dir.join("maho_mail.db.key"))
        .map_err(|error| failure("NOT_FOUND", format!("maho_mail.db.key: {error}")))?;
    let key = key.trim();
    if !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(failure("INVALID_REQUEST", "maho_mail.db.key is not a hex key"));
    }
    let staging = tempfile::Builder::new()
        .prefix("ferryx-maho-import-")
        .tempdir()
        .map_err(|error| failure("INTERNAL", error.to_string()))?
        .keep();
    let plain = staging.join("plain.db");
    // Maho keyed the database with the hex string as a passphrase. The key travels on stdin, never argv.
    let script = format!(
        "PRAGMA key = '{key}';\nATTACH DATABASE '{}' AS plaintext KEY '';\nSELECT sqlcipher_export('plaintext');\nDETACH DATABASE plaintext;\n",
        plain.display().to_string().replace('\'', "''"),
    );
    let run = || {
        let mut child = std::process::Command::new("sqlcipher")
            .arg(&db)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        use std::io::Write;
        child.stdin.take().expect("piped stdin").write_all(script.as_bytes())?;
        child.wait_with_output()
    };
    let outcome = match run() {
        Ok(output) if output.status.success() && plain.exists() => return Ok(plain),
        Ok(output) => failure(
            "INVALID_REQUEST",
            format!("maho_mail.db did not open with its key: {}", String::from_utf8_lossy(&output.stderr).trim()),
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            failure("UNSUPPORTED", "sqlcipher is not installed (brew install sqlcipher)")
        }
        Err(error) => failure("INTERNAL", error.to_string()),
    };
    let _ = std::fs::remove_dir_all(&staging);
    Err(outcome)
}

fn run_import(maho_dir: &Path) -> serde_json::Value {
    let legacy_key = match std::fs::read(maho_dir.join(".encryption_key")) {
        Ok(key) => key,
        Err(error) => return failure("NOT_FOUND", format!(".encryption_key: {error}")),
    };
    let plain = match export_plain_copy(maho_dir) {
        Ok(plain) => plain,
        Err(value) => return value,
    };
    let staging = plain.parent().map(Path::to_path_buf);
    let reply = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure("INTERNAL", error.to_string()))
        .map(|runtime| {
            runtime.block_on(crate::daemon::DaemonClient::new().send_request(DaemonRequest::MailImportLegacy {
                plain_copy: plain.clone(),
                legacy_key,
            }))
        });
    // The daemon removes the copy; this removes the private directory around it either way.
    if let Some(dir) = staging {
        let _ = std::fs::remove_dir_all(dir);
    }
    match reply {
        Err(value) => value,
        Ok(Ok(DaemonResponse::MailOk { value })) => json!({ "ok": true, "imported": value }),
        Ok(Ok(DaemonResponse::Error { message, code, .. })) => failure(code.as_deref().unwrap_or("INTERNAL"), message),
        Ok(Ok(other)) => failure("INTERNAL", format!("unexpected daemon response: {other:?}")),
        Ok(Err(error)) => failure(&error.code.to_string(), error.message),
    }
}

/// Runs `ferryx-cli mail ...`: prints one JSON value and returns the exit code.
pub fn run_mail_cli(args: &[String]) -> i32 {
    let rest = &args[2.min(args.len())..];
    let (value, code) = match rest.first().map(String::as_str) {
        Some("import-maho") => {
            let from = match rest.get(1).map(String::as_str) {
                None => default_maho_dir(),
                Some("--from") => rest.get(2).map(PathBuf::from),
                Some(_) => None,
            };
            match from {
                Some(dir) => {
                    let value = run_import(&dir);
                    let code = if value["ok"] == true { 0 } else { 1 };
                    (value, code)
                }
                None => (failure("INVALID_REQUEST", MAIL_USAGE), 2),
            }
        }
        _ => (failure("INVALID_REQUEST", MAIL_USAGE), 2),
    };
    println!("{value}");
    code
}
