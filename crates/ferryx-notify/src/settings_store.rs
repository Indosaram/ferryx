//! Atomic persistence for `<data_dir>/notification-settings.json` and
//! `<data_dir>/notification-diagnostics.json`.

use crate::{NotificationDiagnostics, NotificationSettings};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const NOTIFICATION_SETTINGS_FILE: &str = "notification-settings.json";
pub const NOTIFICATION_DIAGNOSTICS_FILE: &str = "notification-diagnostics.json";

/// Resolves `<data_dir>/notification-settings.json`.
///
/// Under `#[cfg(test)]`, only uses an explicit `FERRYX_DATA_DIR` so unit tests
/// never mutate the developer's home directory.
pub fn settings_path() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join(NOTIFICATION_SETTINGS_FILE))
}

/// Resolves `<data_dir>/notification-diagnostics.json`.
pub fn diagnostics_path() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join(NOTIFICATION_DIAGNOSTICS_FILE))
}

fn data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        std::env::var_os("FERRYX_DATA_DIR").map(PathBuf::from)
    }
    #[cfg(not(test))]
    {
        ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
    }
}

pub fn load_settings_from_path(path: &Path) -> Result<NotificationSettings, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NotificationSettings::default());
        }
        Err(error) => return Err(format!("failed to read notification settings: {error}")),
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            move_corrupt_aside(path, &error.to_string());
            return Ok(NotificationSettings::default());
        }
    };
    match migrate_legacy_settings_json(text) {
        Ok(settings) => Ok(settings),
        Err(error) => {
            move_corrupt_aside(path, &error);
            Ok(NotificationSettings::default())
        }
    }
}

pub fn save_settings_to_path(path: &Path, settings: &NotificationSettings) -> Result<(), String> {
    let normalized = settings.clone().normalized();
    let json = normalized
        .to_json_string()
        .map_err(|error| format!("failed to serialize notification settings: {error}"))?;
    atomic_write_private(path, json.as_bytes(), true)
}

pub fn save_diagnostics_to_path(
    path: &Path,
    diagnostics: &NotificationDiagnostics,
) -> Result<(), String> {
    // Best-effort debug/telemetry file: compact JSON + atomic temp-file rename without
    // forcing SSD/NVMe F_FULLFSYNC barriers on every notification burst.
    let json = serde_json::to_string(diagnostics)
        .map_err(|error| format!("failed to serialize notification diagnostics: {error}"))?;
    atomic_write_private(path, json.as_bytes(), false)
}

/// One-time migration helper accepting legacy `localStorage` JSON or canonical
/// [`NotificationSettings`] JSON, normalizing legacy `0..=100` percentage volumes
/// into `0.0..=1.0`.
pub fn migrate_legacy_settings_json(raw: &str) -> Result<NotificationSettings, String> {
    let mut value: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("invalid settings JSON: {error}"))?;
    if let Some(obj) = value.as_object_mut() {
        if let Some(vol) = obj.get("customSoundVolume").and_then(|v| v.as_f64()) {
            if vol > 1.0 && vol <= 100.0 {
                obj.insert(
                    "customSoundVolume".to_string(),
                    serde_json::json!(vol / 100.0),
                );
            }
        }
    }
    let parsed: NotificationSettings = serde_json::from_value(value)
        .map_err(|error| format!("invalid notification settings schema: {error}"))?;
    Ok(parsed.normalized())
}

fn move_corrupt_aside(path: &Path, reason: &str) {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| NOTIFICATION_SETTINGS_FILE.to_string());
    let aside = path.with_file_name(format!("{name}.corrupt-{millis}"));
    let _ = std::fs::rename(path, &aside);
    tracing::warn!(
        reason,
        path = %path.display(),
        kept = %aside.display(),
        "unreadable notification settings moved aside; starting with defaults"
    );
}

fn atomic_write_private(path: &Path, bytes: &[u8], sync: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create settings directory: {error}"))?;
    }
    let temp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    write_private_file(&temp, bytes, sync)
        .map_err(|error| format!("failed to write temp notification file: {error}"))?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        format!("failed to rename temp notification file: {error}")
    })
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FinishedMode;
    use tempfile::TempDir;

    #[test]
    fn missing_settings_file_returns_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(NOTIFICATION_SETTINGS_FILE);
        assert_eq!(
            load_settings_from_path(&path).unwrap(),
            NotificationSettings::default()
        );
    }

    #[test]
    fn save_and_reload_settings_round_trips_atomically() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(NOTIFICATION_SETTINGS_FILE);
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.include_mail_in_dock_badge = true;
        settings.phone_finished_mode = FinishedMode::EveryTurn;
        settings.custom_sound_volume = 0.42;

        save_settings_to_path(&path, &settings).unwrap();
        let loaded = load_settings_from_path(&path).unwrap();
        assert_eq!(loaded, settings);
    }

    #[test]
    fn corrupt_settings_file_is_moved_aside_and_defaults_returned() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(NOTIFICATION_SETTINGS_FILE);
        std::fs::write(&path, b"{not valid json").unwrap();

        let loaded = load_settings_from_path(&path).unwrap();
        assert_eq!(loaded, NotificationSettings::default());
        assert!(!path.exists());
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[test]
    fn legacy_settings_migration_fills_new_defaults_and_normalizes_volume() {
        let legacy = r#"{
            "enabled": false,
            "agentTaskComplete": true,
            "terminalBell": true,
            "attentionFrame": false,
            "customSoundId": "custom",
            "customSoundPath": "/tmp/ding.wav",
            "customSoundVolume": 75,
            "phoneNeedsInput": false,
            "phoneFinishedMode": "everyTurn"
        }"#;
        let migrated = migrate_legacy_settings_json(legacy).unwrap();
        assert!(!migrated.enabled);
        assert!(migrated.terminal_bell);
        assert!(!migrated.attention_frame);
        assert!(migrated.osc_notifications);
        assert!(!migrated.include_mail_in_dock_badge);
        assert!((migrated.custom_sound_volume - 0.75).abs() < 1e-6);
        assert_eq!(migrated.phone_finished_mode, FinishedMode::EveryTurn);
    }

    #[test]
    fn save_diagnostics_writes_compact_valid_json_atomically_without_leaving_tmp_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(NOTIFICATION_DIAGNOSTICS_FILE);
        let mut diag = NotificationDiagnostics {
            gui_snapshot_present: true,
            bundle_or_aumid: Some("com.ferryx.desktop".to_string()),
            permission_summary: "authorized".to_string(),
            revision: 42,
            ..Default::default()
        };
        for i in 0..crate::diagnostics::MAX_DIAGNOSTIC_EVENTS {
            diag.push_event(crate::DiagnosticEvent {
                timestamp_ms: 1_700_000_000_000 + i as u64,
                kind: "session_state".to_string(),
                key: Some(crate::AttentionKey::Session {
                    host_id: "local".to_string(),
                    backend_session_id: format!("sess-{i}"),
                }),
                outcome: "banner_shown".to_string(),
                detail: Some(format!("episode-{i}")),
            });
        }

        save_diagnostics_to_path(&path, &diag).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains('\n'),
            "diagnostics JSON should be compact single-line"
        );
        let parsed: NotificationDiagnostics = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, diag);

        let leftover_tmps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "atomic rename must not leave .tmp files"
        );
    }

    #[test]
    fn save_diagnostics_handles_missing_nested_parent_and_unwritable_target_dir() {
        let dir = TempDir::new().unwrap();
        let nested = dir
            .path()
            .join("deep")
            .join("nested")
            .join(NOTIFICATION_DIAGNOSTICS_FILE);
        let diag = NotificationDiagnostics::default();
        save_diagnostics_to_path(&nested, &diag).unwrap();
        assert!(nested.is_file());

        // Bad condition: target path is an existing directory -> rename fails and cleans up temp file.
        let bad_target = dir.path().join("existing-dir-as-file.json");
        std::fs::create_dir(&bad_target).unwrap();
        assert!(save_diagnostics_to_path(&bad_target, &diag).is_err());
        let leftover_tmps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "failed rename must remove temp file"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_save_diagnostics_compact_no_sync_vs_pretty_sync() {
        let dir = TempDir::new().unwrap();
        let path_after = dir.path().join("diag-after.json");
        let path_before = dir.path().join("diag-before.json");
        let mut diag = NotificationDiagnostics {
            gui_snapshot_present: true,
            bundle_or_aumid: Some("com.ferryx.desktop".to_string()),
            permission_summary: "authorized".to_string(),
            revision: 1,
            ..Default::default()
        };
        for i in 0..crate::diagnostics::MAX_DIAGNOSTIC_EVENTS {
            diag.push_event(crate::DiagnosticEvent {
                timestamp_ms: 1_700_000_000_000 + i as u64,
                kind: "session_state".to_string(),
                key: Some(crate::AttentionKey::Session {
                    host_id: "local".to_string(),
                    backend_session_id: format!("sess-{i}"),
                }),
                outcome: "banner_shown".to_string(),
                detail: Some(format!("episode-{i}")),
            });
        }

        let n = 50usize;
        let t0 = std::time::Instant::now();
        for i in 0..n {
            diag.revision = i as u64;
            let pretty = serde_json::to_string_pretty(&diag).unwrap();
            atomic_write_private(&path_before, pretty.as_bytes(), true).unwrap();
        }
        let before_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        for i in 0..n {
            diag.revision = i as u64;
            save_diagnostics_to_path(&path_after, &diag).unwrap();
        }
        let after_ms = t1.elapsed().as_secs_f64() * 1000.0;

        println!(
            "10WH_BENCH notify_diagnostics_write writes={} before_ms={:.3} after_ms={:.3} speedup={:.2}x",
            n,
            before_ms,
            after_ms,
            before_ms / after_ms.max(0.001)
        );
    }
}
