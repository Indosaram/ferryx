//! Redacted phone connection diagnostics, uploaded by a paired device.
//!
//! The phone keeps a small ring of allowlisted connection events (route races, tunnel opens and
//! closes, schema verdicts, stalled reads) and flushes it to `POST /api/v1/device-logs`. That
//! route is served only inside the paired end-to-end channel; nothing here is reachable over
//! plaintext relay HTTP. Every event is re-sanitized on the host: unknown kinds are dropped,
//! unknown keys are stripped, and string fields must be bare upper-case codes or lower-camel
//! read names after `sanitize_public_string`, so no URL, token, path or prose is ever stored.
//!
//! Storage is `<data>/logs/device-logs/<device>.jsonl`, owner-only (`0600` files, `0700`
//! directory on Unix; a user-only ACL on Windows), rotated across three files of at most 1 MiB
//! per device, expired after seven days, and capped at 32 MiB for the whole host with the oldest
//! rotated file evicted first.
#![cfg_attr(not(test), allow(dead_code))]

use std::cmp::Reverse;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use serde_json::{Map, Value};

use crate::remote::browser_security::sanitize_public_string;

pub const DEVICE_LOGS_PATH: &str = "/api/v1/device-logs";
/// Mirrors `MAX_DIAGNOSTIC_BYTES` in `ui/src/lib/deviceDiagnostics.ts`.
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
/// Mirrors `MAX_DIAGNOSTIC_EVENTS` in `ui/src/lib/deviceDiagnostics.ts`.
pub const MAX_EVENTS_PER_UPLOAD: usize = 512;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// The live file plus two rotated generations per device.
pub const ROTATED_FILES: usize = 3;
pub const MAX_FILE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const HOST_CAP_BYTES: u64 = 32 * 1024 * 1024;
pub const UPLOAD_SCHEMA: u64 = 1;

const MAX_DEVICE_ID_LEN: usize = 64;
const MAX_DURATION_MS: u64 = 86_400_000;
const MAX_ATTEMPT: u64 = 1_000;
const MAX_STATUS: u64 = 599;

/// Mirrors `DEVICE_DIAGNOSTIC_KINDS` in `ui/src/lib/deviceDiagnostics.ts`.
const EVENT_KINDS: &[&str] = &[
    "route_race_start",
    "route_race_winner",
    "route_race_fail",
    "tunnel_open",
    "tunnel_close",
    "tunnel_resume_probe",
    "schema_gate",
    "attach_dial",
    "attach_backoff",
    "replay_gap",
    "input_reset",
    "stalled_read",
    "mutation_failed",
];
/// Mirrors `DIAGNOSTIC_ROUTES` in `ui/src/lib/deviceDiagnostics.ts`.
const ROUTES: &[&str] = &["lan", "tailscale", "mdns", "relay", "direct", "none"];
const SCHEMA_VERDICTS: &[&str] = &["exact", "compatibleSkew", "incompatible"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeviceLogsError {
    #[error("device id must be 1-64 ASCII letters, digits, '-' or '_'")]
    InvalidDeviceId,
    #[error("device log upload exceeds {MAX_PAYLOAD_BYTES} bytes")]
    PayloadTooLarge,
    #[error("device log upload is not a schema-1 event batch")]
    MalformedPayload,
    #[error("device log storage failed: {0}")]
    Storage(String),
}

impl DeviceLogsError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidDeviceId | Self::MalformedPayload => StatusCode::BAD_REQUEST,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidDeviceId => "INVALID_DEVICE_ID",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::MalformedPayload => "INVALID_REQUEST",
            Self::Storage(_) => "INTERNAL_ERROR",
        }
    }

    /// The structured `{ code, message }` body; a storage failure never names a host path.
    pub fn body(&self) -> Value {
        let message = match self {
            Self::Storage(_) => "device log storage failed".to_string(),
            other => other.to_string(),
        };
        serde_json::json!({ "code": self.code(), "message": message })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceLogsReceipt {
    pub accepted: usize,
    pub dropped: usize,
}

/// A device id becomes a file name, so only `[A-Za-z0-9_-]{1,64}` is accepted: no dot, no
/// separator, so `..`, `/` and `\` can never reach the path.
pub fn validate_device_id(raw: &str) -> Result<String, DeviceLogsError> {
    let valid = !raw.is_empty()
        && raw.len() <= MAX_DEVICE_ID_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(raw.to_string())
    } else {
        Err(DeviceLogsError::InvalidDeviceId)
    }
}

fn has_pin_like_run(value: &str) -> bool {
    let mut run = 0;
    for byte in value.bytes() {
        run = if byte.is_ascii_digit() { run + 1 } else { 0 };
        if run >= 6 {
            return true;
        }
    }
    false
}

/// `^[A-Z][A-Z0-9_]{0,63}$` with no six-digit run.
fn sanitized_code(raw: &Value) -> Option<String> {
    let value = sanitize_public_string(raw.as_str()?);
    let mut bytes = value.bytes();
    let first_ok = bytes.next().is_some_and(|byte| byte.is_ascii_uppercase());
    let rest_ok =
        bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    (first_ok && rest_ok && value.len() <= 64 && !has_pin_like_run(&value)).then_some(value)
}

/// `^[a-z][A-Za-z0-9_.-]{0,47}$` with no six-digit run.
fn sanitized_read(raw: &Value) -> Option<String> {
    let value = sanitize_public_string(raw.as_str()?);
    let mut bytes = value.bytes();
    let first_ok = bytes.next().is_some_and(|byte| byte.is_ascii_lowercase());
    let rest_ok =
        bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    (first_ok && rest_ok && value.len() <= 48 && !has_pin_like_run(&value)).then_some(value)
}

fn one_of(raw: &Value, allowed: &[&str]) -> Option<String> {
    let value = raw.as_str()?;
    allowed.contains(&value).then(|| value.to_string())
}

fn bounded(raw: &Value, max: u64) -> Option<u64> {
    raw.as_u64().filter(|value| *value <= max)
}

/// The allowlisted projection of one event, or `None` when it is not a known event at all.
fn sanitize_event(raw: &Value) -> Option<Value> {
    let input = raw.as_object()?;
    let kind = one_of(input.get("kind")?, EVENT_KINDS)?;
    let at_ms = input.get("atMs")?.as_u64()?;
    let mut out = Map::new();
    out.insert("kind".into(), Value::String(kind));
    out.insert("atMs".into(), Value::from(at_ms));
    if let Some(code) = input.get("code").and_then(sanitized_code) {
        out.insert("code".into(), Value::String(code));
    }
    if let Some(route) = input.get("route").and_then(|value| one_of(value, ROUTES)) {
        out.insert("route".into(), Value::String(route));
    }
    for (key, max) in [
        ("durationMs", MAX_DURATION_MS),
        ("attempt", MAX_ATTEMPT),
        ("status", MAX_STATUS),
    ] {
        if let Some(value) = input.get(key).and_then(|value| bounded(value, max)) {
            out.insert(key.into(), Value::from(value));
        }
    }
    if let Some(schema) = input
        .get("schema")
        .and_then(|value| one_of(value, SCHEMA_VERDICTS))
    {
        out.insert("schema".into(), Value::String(schema));
    }
    if let Some(read) = input.get("read").and_then(sanitized_read) {
        out.insert("read".into(), Value::String(read));
    }
    Some(Value::Object(out))
}

/// Parses and sanitizes one upload body: `{ "schema": 1, "events": [...] }`. Returns the kept
/// events and how many were dropped.
pub fn sanitize_upload(body: &[u8]) -> Result<(Vec<Value>, usize), DeviceLogsError> {
    if body.len() > MAX_PAYLOAD_BYTES {
        return Err(DeviceLogsError::PayloadTooLarge);
    }
    let parsed: Value =
        serde_json::from_slice(body).map_err(|_| DeviceLogsError::MalformedPayload)?;
    let object = parsed
        .as_object()
        .ok_or(DeviceLogsError::MalformedPayload)?;
    if object.get("schema").and_then(Value::as_u64) != Some(UPLOAD_SCHEMA) {
        return Err(DeviceLogsError::MalformedPayload);
    }
    let events = object
        .get("events")
        .and_then(Value::as_array)
        .ok_or(DeviceLogsError::MalformedPayload)?;
    let kept: Vec<Value> = events
        .iter()
        .filter_map(sanitize_event)
        .take(MAX_EVENTS_PER_UPLOAD)
        .collect();
    let dropped = events.len() - kept.len();
    Ok((kept, dropped))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceLogLimits {
    pub max_file_bytes: u64,
    pub rotated_files: usize,
    pub max_age: Duration,
    pub host_cap_bytes: u64,
}

impl Default for DeviceLogLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_FILE_BYTES,
            rotated_files: ROTATED_FILES,
            max_age: MAX_FILE_AGE,
            host_cap_bytes: HOST_CAP_BYTES,
        }
    }
}

fn storage_error(error: impl std::fmt::Display) -> DeviceLogsError {
    DeviceLogsError::Storage(error.to_string())
}

/// The per-host device log directory. All methods do synchronous disk I/O: call them through
/// `ferryx_foundation::blocking::run_blocking` (see [`ingest_device_logs`]).
#[derive(Debug, Clone)]
pub struct DeviceLogStore {
    root: PathBuf,
    limits: DeviceLogLimits,
}

impl DeviceLogStore {
    pub fn new(data_dir: &Path) -> Self {
        Self::with_limits(data_dir, DeviceLogLimits::default())
    }

    pub fn with_limits(data_dir: &Path, limits: DeviceLogLimits) -> Self {
        Self {
            root: data_dir.join("logs").join("device-logs"),
            limits,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn file_path(&self, device_id: &str, generation: usize) -> PathBuf {
        if generation == 0 {
            self.root.join(format!("{device_id}.jsonl"))
        } else {
            self.root.join(format!("{device_id}.jsonl.{generation}"))
        }
    }

    fn ensure_root(&self) -> Result<(), DeviceLogsError> {
        if let Ok(meta) = fs::symlink_metadata(&self.root) {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(storage_error(
                    "device log directory is not a real directory",
                ));
            }
        } else {
            fs::create_dir_all(&self.root).map_err(storage_error)?;
        }
        crate::ssh::helper_runtime::private_file(&self.root).map_err(storage_error)
    }

    /// Appends sanitized events for one device, rotating, expiring and capping as needed.
    pub fn append(
        &self,
        device_id: &str,
        events: &[Value],
        now: SystemTime,
    ) -> Result<(), DeviceLogsError> {
        let device_id = validate_device_id(device_id)?;
        self.ensure_root()?;
        self.expire(now)?;
        if events.is_empty() {
            return Ok(());
        }
        let mut lines = Vec::new();
        for event in events {
            serde_json::to_writer(&mut lines, event).map_err(storage_error)?;
            lines.push(b'\n');
        }
        let live = self.file_path(&device_id, 0);
        let current = match fs::symlink_metadata(&live) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(storage_error("device log file is not a regular file"));
            }
            Ok(meta) => meta.len(),
            Err(_) => 0,
        };
        if current > 0 && current + lines.len() as u64 > self.limits.max_file_bytes {
            self.rotate(&device_id)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&live).map_err(storage_error)?;
        file.write_all(&lines).map_err(storage_error)?;
        file.flush().map_err(storage_error)?;
        drop(file);
        crate::ssh::helper_runtime::private_file(&live).map_err(storage_error)?;
        self.enforce_host_cap()
    }

    /// `<id>.jsonl` -> `.1` -> `.2`; the oldest generation past the limit is deleted.
    fn rotate(&self, device_id: &str) -> Result<(), DeviceLogsError> {
        let last = self.limits.rotated_files.saturating_sub(1);
        if last == 0 {
            return remove_if_present(&self.file_path(device_id, 0));
        }
        remove_if_present(&self.file_path(device_id, last))?;
        for generation in (0..last).rev() {
            let from = self.file_path(device_id, generation);
            if fs::symlink_metadata(&from).is_ok() {
                fs::rename(&from, self.file_path(device_id, generation + 1))
                    .map_err(storage_error)?;
            }
        }
        Ok(())
    }

    fn log_files(&self) -> Result<Vec<LogFile>, DeviceLogsError> {
        let mut files = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(error) => return Err(storage_error(error)),
        };
        for entry in entries {
            let entry = entry.map_err(storage_error)?;
            let Some(generation) = entry.file_name().to_str().and_then(log_generation) else {
                continue;
            };
            let meta = fs::symlink_metadata(entry.path()).map_err(storage_error)?;
            if !meta.is_file() {
                continue;
            }
            files.push(LogFile {
                path: entry.path(),
                generation,
                bytes: meta.len(),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
        }
        Ok(files)
    }

    fn expire(&self, now: SystemTime) -> Result<(), DeviceLogsError> {
        for file in self.log_files()? {
            let age = now.duration_since(file.modified).unwrap_or_default();
            if age > self.limits.max_age {
                remove_if_present(&file.path)?;
            }
        }
        Ok(())
    }

    /// Keeps the whole directory within the host cap, evicting the oldest rotated file first.
    fn enforce_host_cap(&self) -> Result<(), DeviceLogsError> {
        let mut files = self.log_files()?;
        let mut total: u64 = files.iter().map(|file| file.bytes).sum();
        if total <= self.limits.host_cap_bytes {
            return Ok(());
        }
        files.sort_by_key(|file| (Reverse(file.generation), file.modified));
        for file in files {
            if total <= self.limits.host_cap_bytes {
                break;
            }
            remove_if_present(&file.path)?;
            total = total.saturating_sub(file.bytes);
        }
        Ok(())
    }
}

struct LogFile {
    path: PathBuf,
    generation: usize,
    bytes: u64,
    modified: SystemTime,
}

/// `<id>.jsonl` is generation 0 and `<id>.jsonl.<n>` generation n; anything else is not ours.
fn log_generation(name: &str) -> Option<usize> {
    let (stem, generation) = match name.rsplit_once(".jsonl.") {
        Some((stem, suffix)) => (
            stem,
            suffix.parse::<usize>().ok().filter(|value| *value > 0)?,
        ),
        None => (name.strip_suffix(".jsonl")?, 0),
    };
    validate_device_id(stem).ok().map(|_| generation)
}

fn remove_if_present(path: &Path) -> Result<(), DeviceLogsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(storage_error(error)),
    }
}

/// The `POST /api/v1/device-logs` handler body, for a request that already arrived inside the
/// paired end-to-end channel and was authenticated as `device_id`. Validation runs first so a
/// bad id answers `400` and an oversized body `413` without touching the disk.
pub async fn ingest_device_logs(
    data_dir: PathBuf,
    device_id: &str,
    body: bytes::Bytes,
) -> Result<DeviceLogsReceipt, DeviceLogsError> {
    let device_id = validate_device_id(device_id)?;
    let (events, dropped) = sanitize_upload(&body)?;
    let accepted = events.len();
    let store = DeviceLogStore::new(&data_dir);
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(store.append(&device_id, &events, SystemTime::now()))
    })
    .await
    .map_err(|_| DeviceLogsError::Storage("blocking task failed".into()))??;
    Ok(DeviceLogsReceipt { accepted, dropped })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn upload(events: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({ "schema": 1, "events": events })).unwrap()
    }

    fn event(at_ms: u64) -> Value {
        json!({
            "kind": "route_race_fail",
            "atMs": at_ms,
            "code": "DIRECT_ROUTE_UNAVAILABLE",
            "route": "tailscale",
            "durationMs": 1234,
            "attempt": 3,
        })
    }

    fn set_age(path: &Path, now: SystemTime, age: Duration) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(now - age).unwrap();
    }

    #[test]
    fn traversal_and_separator_device_ids_are_rejected_with_400() {
        let too_long = "x".repeat(65);
        for raw in [
            "../evil",
            "..",
            "a/b",
            "a\\b",
            "",
            "dev.ice",
            too_long.as_str(),
        ] {
            let error = validate_device_id(raw).unwrap_err();
            assert_eq!(error, DeviceLogsError::InvalidDeviceId, "{raw}");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(validate_device_id("phone_1-A").unwrap(), "phone_1-A");
    }

    #[test]
    fn payload_over_256_kib_is_rejected_with_413() {
        let body = vec![b' '; MAX_PAYLOAD_BYTES + 1];
        let error = sanitize_upload(&body).unwrap_err();
        assert_eq!(error, DeviceLogsError::PayloadTooLarge);
        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn unknown_kinds_and_keys_are_dropped_and_urls_never_survive() {
        let (kept, dropped) = sanitize_upload(&upload(vec![
            json!({
                "kind": "tunnel_open",
                "atMs": 7,
                "code": "https://relay.example.com/attach?token=secret-bearer#ticket=abc",
                "read": "/Users/someone/.ferryx",
                "token": "secret-bearer",
                "message": "free text",
                "route": "carrier-pigeon",
                "status": 9999,
            }),
            json!({ "kind": "keystroke", "atMs": 8 }),
            json!({ "kind": "stalled_read", "atMs": 9, "read": "accountWorktrees", "code": "PIN_123456" }),
        ]))
        .unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(kept[0], json!({ "kind": "tunnel_open", "atMs": 7 }));
        assert_eq!(
            kept[1],
            json!({ "kind": "stalled_read", "atMs": 9, "read": "accountWorktrees" })
        );
        let stored = serde_json::to_string(&kept).unwrap();
        for leaked in ["token", "ticket", "secret", "/Users", "123456"] {
            assert!(!stored.contains(leaked), "{leaked} leaked into {stored}");
        }
    }

    #[test]
    fn a_body_that_is_not_a_schema_1_batch_is_a_400() {
        let bodies: [&[u8]; 3] = [b"nope", br#"{"schema":2,"events":[]}"#, br#"{"schema":1}"#];
        for body in bodies {
            let error = sanitize_upload(body).unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn each_device_rotates_across_three_files_of_bounded_size() {
        let dir = tempfile::tempdir().unwrap();
        let limits = DeviceLogLimits {
            max_file_bytes: 4 * 1024,
            ..DeviceLogLimits::default()
        };
        let store = DeviceLogStore::with_limits(dir.path(), limits);
        let now = SystemTime::now();
        for batch in 0..40u64 {
            let events: Vec<Value> = (0..10).map(|index| event(batch * 10 + index)).collect();
            store.append("phone-1", &events, now).unwrap();
        }
        let root = store.root();
        for generation in ["phone-1.jsonl", "phone-1.jsonl.1", "phone-1.jsonl.2"] {
            let meta = fs::metadata(root.join(generation)).unwrap();
            assert!(
                meta.len() <= limits.max_file_bytes,
                "{generation} is {} bytes",
                meta.len()
            );
        }
        assert!(!root.join("phone-1.jsonl.3").exists());
        let newest = fs::read_to_string(root.join("phone-1.jsonl")).unwrap();
        assert!(newest.contains("\"atMs\":399"));
        for line in newest.lines() {
            serde_json::from_str::<Value>(line).unwrap();
        }
    }

    #[test]
    fn files_older_than_seven_days_expire() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceLogStore::new(dir.path());
        let now = SystemTime::now();
        store.append("old-phone", &[event(1)], now).unwrap();
        store.append("recent-phone", &[event(2)], now).unwrap();
        set_age(
            &store.root().join("old-phone.jsonl"),
            now,
            MAX_FILE_AGE + Duration::from_secs(60),
        );
        set_age(
            &store.root().join("recent-phone.jsonl"),
            now,
            Duration::from_secs(6 * 24 * 60 * 60),
        );

        store.append("other-phone", &[event(3)], now).unwrap();

        assert!(!store.root().join("old-phone.jsonl").exists());
        assert!(store.root().join("recent-phone.jsonl").exists());
        assert!(store.root().join("other-phone.jsonl").exists());
    }

    #[test]
    fn the_host_cap_evicts_the_oldest_rotated_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let limits = DeviceLogLimits {
            max_file_bytes: 2 * 1024,
            host_cap_bytes: 6 * 1024,
            ..DeviceLogLimits::default()
        };
        let store = DeviceLogStore::with_limits(dir.path(), limits);
        let now = SystemTime::now();
        for batch in 0..30u64 {
            let events: Vec<Value> = (0..5).map(|index| event(batch * 5 + index)).collect();
            store.append("phone-a", &events, now).unwrap();
            store.append("phone-b", &events, now).unwrap();
        }
        let total: u64 = fs::read_dir(store.root())
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum();
        assert!(total <= limits.host_cap_bytes, "{total} bytes kept");
        // Live files survive; the rotated generations are what the cap removed.
        assert!(store.root().join("phone-a.jsonl").exists());
        assert!(store.root().join("phone-b.jsonl").exists());
        assert!(
            !store.root().join("phone-a.jsonl.2").exists()
                || !store.root().join("phone-b.jsonl.2").exists()
        );
    }

    #[test]
    fn files_outside_the_naming_scheme_are_left_alone() {
        assert_eq!(log_generation("phone.jsonl"), Some(0));
        assert_eq!(log_generation("phone.jsonl.2"), Some(2));
        assert_eq!(log_generation("phone.jsonl.0"), None);
        assert_eq!(log_generation("notes.txt"), None);
        assert_eq!(log_generation("..jsonl"), None);
    }

    #[cfg(unix)]
    #[test]
    fn log_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceLogStore::new(dir.path());
        store
            .append("phone-1", &[event(1)], SystemTime::now())
            .unwrap();
        let file_mode = fs::metadata(store.root().join("phone-1.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        let dir_mode = fs::metadata(store.root()).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
        assert_eq!(dir_mode & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_log_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceLogStore::new(dir.path());
        store
            .append("phone-1", &[event(1)], SystemTime::now())
            .unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, b"").unwrap();
        let live = store.root().join("phone-1.jsonl");
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink(&target, &live).unwrap();
        assert!(matches!(
            store.append("phone-1", &[event(2)], SystemTime::now()),
            Err(DeviceLogsError::Storage(_))
        ));
        assert_eq!(fs::read(&target).unwrap(), b"");
    }

    #[tokio::test]
    async fn ingest_validates_before_touching_disk_and_stores_the_sanitized_batch() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();

        let error = ingest_device_logs(
            data.clone(),
            "../evil",
            bytes::Bytes::from(upload(vec![event(1)])),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(!data.join("logs").exists());

        let oversized = bytes::Bytes::from(vec![b' '; MAX_PAYLOAD_BYTES + 1]);
        let error = ingest_device_logs(data.clone(), "phone-1", oversized)
            .await
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!data.join("logs").exists());

        let receipt = ingest_device_logs(
            data.clone(),
            "phone-1",
            bytes::Bytes::from(upload(vec![event(1), json!({ "kind": "nope", "atMs": 2 })])),
        )
        .await
        .unwrap();
        assert_eq!(
            receipt,
            DeviceLogsReceipt {
                accepted: 1,
                dropped: 1
            }
        );
        let stored = fs::read_to_string(data.join("logs/device-logs/phone-1.jsonl")).unwrap();
        assert_eq!(stored.lines().count(), 1);
    }
}
