//! `ferryx-cli notify diag [--json]` — inspect desktop notification diagnostics,
//! live permissions, bundle/AUMID identity, settings, window presence, and the
//! last 64 lifecycle/suppression events.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use ferryx_notify::{
    AttentionCounts, DiagnosticEvent, NotificationDiagnostics, NotificationSettings, WindowPresence,
};
use serde::Serialize;

pub const NOTIFY_USAGE: &str = "expected `ferryx-cli notify diag [--json]`";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyCliCommand {
    Diag { json: bool },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyDiagReport {
    pub gui_snapshot_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_or_aumid: Option<String>,
    pub permission_summary: String,
    pub permission_status: crate::notification::NotificationPermissionStatusDto,
    pub settings_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics_path: Option<String>,
    pub settings: NotificationSettings,
    pub presence: BTreeMap<String, WindowPresence>,
    pub revision: u64,
    pub counts: AttentionCounts,
    pub events: VecDeque<DiagnosticEvent>,
}

pub fn parse_notify_cli<I, T>(args: I) -> Result<NotifyCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|a| a.as_ref().to_string()).collect();
    if args.get(1).map(String::as_str) != Some("notify") {
        return Err(NOTIFY_USAGE.into());
    }
    if args.get(2).map(String::as_str) != Some("diag") {
        return Err(NOTIFY_USAGE.into());
    }
    let mut json = false;
    for arg in args.iter().skip(3) {
        match arg.as_str() {
            "--json" => json = true,
            "--help" | "-h" => return Err(NOTIFY_USAGE.into()),
            other => return Err(format!("unknown argument `{other}`\n{NOTIFY_USAGE}")),
        }
    }
    Ok(NotifyCliCommand::Diag { json })
}

pub fn run_notify_cli(args: &[String]) -> i32 {
    if args
        .get(2)
        .is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"))
    {
        println!("{NOTIFY_USAGE}");
        return 0;
    }
    let command = match parse_notify_cli(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("failed to start CLI runtime: {error}");
            return 1;
        }
    };
    let outcome = runtime.block_on(crate::ipc::run_blocking(|| {
        collect_report().map_err(crate::ipc::IpcError::internal)
    }));
    match outcome {
        Ok(report) => {
            let NotifyCliCommand::Diag { json } = command;
            if json {
                match serde_json::to_string_pretty(&report) {
                    Ok(rendered) => println!("{rendered}"),
                    Err(error) => {
                        eprintln!("failed to serialize notify diagnostics: {error}");
                        return 1;
                    }
                }
            } else {
                print!("{}", format_report_text(&report));
            }
            0
        }
        Err(error) => {
            eprintln!("{}", error.message);
            1
        }
    }
}

fn data_dir() -> Result<PathBuf, String> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .ok_or_else(|| "NOTIFY_DIAG_NO_DATA_DIR: set FERRYX_DATA_DIR or HOME".to_string())
}

fn collect_report() -> Result<NotifyDiagReport, String> {
    let dir = data_dir()?;
    let perm_status = crate::notification::query_fresh_permission_status();
    let fallback_identity = resolve_cli_bundle_or_aumid();
    collect_report_in(&dir, perm_status, fallback_identity)
}

fn resolve_cli_bundle_or_aumid() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let (bundle_id, bundle_name) = crate::permissions::current_bundle_identity();
        bundle_id.or(bundle_name)
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("FERRYX_AUMID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Some("Ferryx".to_string())
    }
}

fn format_permission_summary(
    status: &crate::notification::NotificationPermissionStatusDto,
) -> String {
    if !status.supported {
        return "unsupported (unbundled or headless CLI process)".to_string();
    }
    if !status.authoritative {
        return format!("non-authoritative ({:?})", status.platform).to_lowercase();
    }
    format!(
        "{:?} (alerts={:?}, sounds={:?}, badges={:?})",
        status.authorization, status.alerts_enabled, status.sounds_enabled, status.badges_enabled
    )
}

fn parse_settings_with_legacy_volume(raw: &str) -> Result<NotificationSettings, String> {
    #[cfg(feature = "desktop")]
    {
        crate::notification::settings_store::migrate_legacy_settings_json(raw)
    }
    #[cfg(not(feature = "desktop"))]
    {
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
}

pub(crate) fn collect_report_in(
    data_dir: &Path,
    live_permission_status: crate::notification::NotificationPermissionStatusDto,
    fallback_bundle_or_aumid: Option<String>,
) -> Result<NotifyDiagReport, String> {
    let settings_file = data_dir.join("notification-settings.json");
    let diagnostics_file = data_dir.join("notification-diagnostics.json");

    let (settings_present, settings) = if settings_file.is_file() {
        let raw = std::fs::read_to_string(&settings_file)
            .map_err(|error| format!("failed to read {}: {error}", settings_file.display()))?;
        let parsed = parse_settings_with_legacy_volume(&raw)
            .map_err(|error| format!("failed to parse {}: {error}", settings_file.display()))?;
        (true, parsed)
    } else {
        (false, NotificationSettings::default())
    };

    let diag: Option<NotificationDiagnostics> = if diagnostics_file.is_file() {
        let raw = std::fs::read_to_string(&diagnostics_file)
            .map_err(|error| format!("failed to read {}: {error}", diagnostics_file.display()))?;
        let parsed: NotificationDiagnostics = serde_json::from_str(&raw)
            .map_err(|error| format!("failed to parse {}: {error}", diagnostics_file.display()))?;
        Some(parsed)
    } else {
        None
    };

    let live_perm_summary = format_permission_summary(&live_permission_status);
    match diag {
        Some(diag) => Ok(NotifyDiagReport {
            gui_snapshot_present: diag.gui_snapshot_present,
            bundle_or_aumid: diag.bundle_or_aumid.or(fallback_bundle_or_aumid),
            permission_summary: if diag.permission_summary.is_empty() {
                live_perm_summary
            } else {
                diag.permission_summary
            },
            permission_status: live_permission_status,
            settings_present,
            settings_path: Some(settings_file.to_string_lossy().into_owned()),
            diagnostics_path: Some(diagnostics_file.to_string_lossy().into_owned()),
            settings,
            presence: diag.presence,
            revision: diag.revision,
            counts: diag.counts,
            events: diag.events,
        }),
        None => Ok(NotifyDiagReport {
            gui_snapshot_present: false,
            bundle_or_aumid: fallback_bundle_or_aumid,
            permission_summary: live_perm_summary,
            permission_status: live_permission_status,
            settings_present,
            settings_path: Some(settings_file.to_string_lossy().into_owned()),
            diagnostics_path: Some(diagnostics_file.to_string_lossy().into_owned()),
            settings,
            presence: BTreeMap::new(),
            revision: 0,
            counts: AttentionCounts::default(),
            events: VecDeque::new(),
        }),
    }
}

pub(crate) fn format_report_text(report: &NotifyDiagReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "guiSnapshotPresent: {}", report.gui_snapshot_present);
    let _ = writeln!(
        out,
        "bundleOrAumid: {}",
        report.bundle_or_aumid.as_deref().unwrap_or("(none)")
    );
    let _ = writeln!(out, "permissionSummary: {}", report.permission_summary);
    let _ = writeln!(
        out,
        "settings: present={} enabled={} agentTaskComplete={} terminalBell={} oscNotifications={} includeMailInDockBadge={} privacySilence={}",
        report.settings_present,
        report.settings.enabled,
        report.settings.agent_task_complete,
        report.settings.terminal_bell,
        report.settings.osc_notifications,
        report.settings.include_mail_in_dock_badge,
        report.settings.privacy_silence,
    );
    let _ = writeln!(
        out,
        "counts: revision={} dockBadge={} trayCount={} stage={} center={} worktrees={} mail={}",
        report.revision,
        report.counts.dock_badge,
        report.counts.tray_count,
        report.counts.inbox_stage,
        report.counts.inbox_center,
        report.counts.worktrees_badge,
        report.counts.mail_badge,
    );
    let _ = writeln!(out, "presence ({} windows):", report.presence.len());
    for (label, p) in &report.presence {
        let _ = writeln!(
            out,
            "  - {label}: focused={} mode={} session={} lastHumanInputMs={}",
            p.focused,
            p.activity_mode,
            p.active_session_ref.as_deref().unwrap_or("-"),
            p.last_human_input_ms,
        );
    }
    let _ = writeln!(out, "events ({}):", report.events.len());
    for ev in &report.events {
        let key_desc = ev
            .key
            .as_ref()
            .map(|k| k.stable_id())
            .unwrap_or_else(|| "-".to_string());
        let detail = ev.detail.as_deref().unwrap_or("");
        let _ = writeln!(
            out,
            "  - [{}] kind={} key={} outcome={}{}",
            ev.timestamp_ms,
            ev.kind,
            key_desc,
            ev.outcome,
            if detail.is_empty() {
                String::new()
            } else {
                format!(" detail={detail}")
            }
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{NotificationPermissionStatusDto, NotificationPlatform};
    use ferryx_notify::{AttentionKey, MAX_DIAGNOSTIC_EVENTS};
    use tempfile::TempDir;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_string()).collect()
    }

    #[test]
    fn parses_notify_diag_and_rejects_invalid_args() {
        assert_eq!(
            parse_notify_cli(argv(&["ferryx-cli", "notify", "diag"])),
            Ok(NotifyCliCommand::Diag { json: false })
        );
        assert_eq!(
            parse_notify_cli(argv(&["ferryx-cli", "notify", "diag", "--json"])),
            Ok(NotifyCliCommand::Diag { json: true })
        );
        assert!(parse_notify_cli(argv(&["ferryx-cli", "notify"])).is_err());
        assert!(parse_notify_cli(argv(&["ferryx-cli", "notify", "bogus"])).is_err());
        assert!(parse_notify_cli(argv(&["ferryx-cli", "notify", "diag", "--bogus"])).is_err());
    }

    #[test]
    fn missing_gui_snapshot_reports_gui_snapshot_present_false_cleanly() {
        let dir = TempDir::new().unwrap();
        let perm =
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Linux, false);
        let report = collect_report_in(dir.path(), perm, Some("com.ferryx.app".into())).unwrap();
        assert!(!report.gui_snapshot_present);
        assert!(!report.settings_present);
        assert_eq!(report.bundle_or_aumid.as_deref(), Some("com.ferryx.app"));
        assert_eq!(report.counts, AttentionCounts::default());
        assert!(report.events.is_empty());
        let text = format_report_text(&report);
        assert!(text.contains("guiSnapshotPresent: false"));
    }

    #[test]
    fn reads_persisted_diagnostics_settings_and_64_events() {
        let dir = TempDir::new().unwrap();
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.include_mail_in_dock_badge = true;
        std::fs::write(
            dir.path().join("notification-settings.json"),
            settings.to_json_string().unwrap(),
        )
        .unwrap();

        let mut diag = NotificationDiagnostics {
            gui_snapshot_present: true,
            bundle_or_aumid: Some("com.ferryx.app".into()),
            permission_summary:
                "Authorized (alerts=Some(true), sounds=Some(true), badges=Some(true))".into(),
            presence: BTreeMap::from([(
                "ws-2".to_string(),
                WindowPresence {
                    focused: true,
                    activity_mode: "worktrees".to_string(),
                    active_session_ref: Some("local:bk-1".to_string()),
                    last_human_input_ms: 42_000,
                },
            )]),
            revision: 9,
            counts: AttentionCounts {
                dock_badge: 2,
                tray_count: 2,
                inbox_stage: 1,
                inbox_center: 1,
                supervisor_needs_you: 1,
                worktrees_badge: 1,
                mail_badge: 1,
            },
            events: VecDeque::new(),
        };
        for i in 0..70u64 {
            diag.push_event(DiagnosticEvent {
                timestamp_ms: 1_000 + i,
                kind: "session_state".to_string(),
                key: Some(AttentionKey::Session {
                    host_id: "local".into(),
                    backend_session_id: format!("s-{i}"),
                }),
                outcome: "needs_you_banner_shown".to_string(),
                detail: None,
            });
        }
        assert_eq!(diag.events.len(), MAX_DIAGNOSTIC_EVENTS);
        std::fs::write(
            dir.path().join("notification-diagnostics.json"),
            serde_json::to_string_pretty(&diag).unwrap(),
        )
        .unwrap();

        let perm =
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Macos, true);
        let report = collect_report_in(dir.path(), perm, None).unwrap();
        assert!(report.gui_snapshot_present);
        assert!(report.settings_present);
        assert!(report.settings.terminal_bell);
        assert!(report.settings.include_mail_in_dock_badge);
        assert_eq!(report.bundle_or_aumid.as_deref(), Some("com.ferryx.app"));
        assert_eq!(report.revision, 9);
        assert_eq!(report.counts.dock_badge, 2);
        assert_eq!(report.events.len(), MAX_DIAGNOSTIC_EVENTS);
        assert!(report.presence.get("ws-2").is_some_and(|w| w.focused));
    }

    #[test]
    fn normalizes_legacy_custom_sound_volume_percentage() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("notification-settings.json"),
            r#"{"enabled":true,"customSoundVolume":75}"#,
        )
        .unwrap();
        let perm =
            NotificationPermissionStatusDto::non_authoritative(NotificationPlatform::Linux, false);
        let report = collect_report_in(dir.path(), perm, None).unwrap();
        assert!(report.settings_present);
        assert!((report.settings.custom_sound_volume - 0.75).abs() < 1e-6);
    }
}
