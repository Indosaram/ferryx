//! Settings commands for the daemon-owned remote desktop host. The daemon holds the host, its
//! pairings and its consent queue; these commands only relay to it. Consent prompts arrive as the
//! daemon remote event `rd-host-consent` `{requestId, clientName}`, which the GUI's remote event
//! bridge re-emits as a Tauri event of the same name.

use super::error::{IpcError, IpcErrorCode};
use super::remote_desktop_host_mic::{self as mic_installer, MicDriverAction};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, RdHostState, REMOTE_DESKTOP_MIC_CAPABILITY,
};
use std::sync::Arc;
use tauri::{AppHandle, Manager, Runtime, State};

/// Maps a host reply. A daemon that knows these requests types every failure, so an untyped
/// error comes from a daemon that predates remote desktop.
fn state_from(response: DaemonResponse) -> Result<RdHostState, IpcError> {
    match response {
        DaemonResponse::RemoteDesktopHostState { state } => Ok(state),
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } => {
            let error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            Err(match details {
                Some(details) => error.with_details(details),
                None => error,
            })
        }
        DaemonResponse::Error { .. } => Err(IpcError::new(
            IpcErrorCode::Custom("RD_UNSUPPORTED".into()),
            "The running Ferryx daemon predates remote desktop; it appears after the daemon restarts",
        )),
        _ => Err(IpcError::internal("Unexpected daemon remote desktop response")),
    }
}

/// Refusal for a microphone request to a daemon without `remoteDesktopMicV1`.
fn mic_daemon_outdated() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom("RD_MIC_DAEMON_OUTDATED".into()),
        mic_installer::DAEMON_OUTDATED_NOTICE,
    )
}

/// Adds the GUI's half of the microphone state. A daemon without `remoteDesktopMicV1` reports
/// none, so the section shows the outdated-service notice instead of a grant it would drop.
fn with_gui_mic(
    mut state: RdHostState,
    mic_supported: bool,
    resource_dir: Option<&std::path::Path>,
) -> RdHostState {
    if !mic_supported {
        state.allow_microphone = false;
        state.mic = Some(mic_installer::daemon_outdated());
    } else if let Some(mic) = state.mic.as_mut() {
        mic_installer::describe(mic, resource_dir);
    }
    state
}

fn resource_dir<R: Runtime>(app: &AppHandle<R>) -> Option<std::path::PathBuf> {
    app.path().resource_dir().ok()
}

#[tauri::command]
pub async fn cmd_rd_host_state<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<RdHostState, IpcError> {
    let mic_supported = daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await;
    let state = state_from(
        daemon
            .send_request(DaemonRequest::RemoteDesktopHostGet)
            .await?,
    )?;
    Ok(with_gui_mic(
        state,
        mic_supported,
        resource_dir(&app).as_deref(),
    ))
}

#[tauri::command]
pub async fn cmd_rd_host_set<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    enabled: bool,
    allow_input: bool,
    allow_clipboard: bool,
    allow_microphone: Option<bool>,
) -> Result<RdHostState, IpcError> {
    let mic_supported = daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await;
    // Only an explicit grant turns the microphone on; an omitted one keeps it off.
    let allow_microphone = allow_microphone.unwrap_or(false);
    if allow_microphone && !mic_supported {
        return Err(mic_daemon_outdated());
    }
    let state = state_from(
        daemon
            .send_request(DaemonRequest::RemoteDesktopHostSet {
                enabled,
                allow_input,
                allow_clipboard,
                allow_microphone,
            })
            .await?,
    )?;
    Ok(with_gui_mic(
        state,
        mic_supported,
        resource_dir(&app).as_deref(),
    ))
}

/// Installs, updates or removes the virtual microphone behind the administrator prompt, then
/// has the daemon probe it again. Failures carry the typed `MIC_INSTALL_*` code; a dismissed
/// prompt is `MIC_INSTALL_CANCELLED` and changes nothing.
#[tauri::command]
pub async fn cmd_rd_host_mic_driver<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    action: MicDriverAction,
) -> Result<RdHostState, IpcError> {
    if !daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await
    {
        return Err(mic_daemon_outdated());
    }
    let resources = resource_dir(&app).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::Custom("MIC_INSTALL_PACKAGE_MISSING".into()),
            mic_installer::MISSING_PACKAGE_NOTICE,
        )
    })?;
    let blocking_resources = resources.clone();
    let outcome =
        crate::ipc::run_blocking(move || Ok(mic_installer::run(action, &blocking_resources)))
            .await?;
    // Probe again even after a failure: an update can fail after the old driver went away.
    let refreshed = daemon
        .send_request(DaemonRequest::RemoteDesktopHostMicRefresh)
        .await;
    // The installer's typed failure outranks a failed re-probe.
    outcome.map_err(|error| {
        IpcError::new(IpcErrorCode::Custom(error.code().into()), error.to_string())
    })?;
    let state = state_from(refreshed?)?;
    Ok(with_gui_mic(state, true, Some(&resources)))
}

#[tauri::command]
pub async fn cmd_rd_host_respond(
    daemon: State<'_, Arc<DaemonClient>>,
    request_id: String,
    approve: bool,
) -> Result<(), IpcError> {
    state_from(
        daemon
            .send_request(DaemonRequest::RemoteDesktopHostRespond {
                request_id,
                approve,
            })
            .await?,
    )
    .map(|_| ())
}

/// The guests named by an `rd-host-mic` event payload `{activeGuests}`.
fn mic_guests(payload: &serde_json::Value) -> Vec<String> {
    payload["activeGuests"]
        .as_array()
        .map(|guests| {
            guests
                .iter()
                .filter_map(|guest| guest.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Guests in `current` that were not talking before: each gets one notification.
fn started_talking(previous: &[String], current: &[String]) -> Vec<String> {
    current
        .iter()
        .filter(|guest| !previous.contains(guest))
        .cloned()
        .collect()
}

/// Follows `rd-host-mic`: the tray shows who talks into this host's virtual microphone, and
/// every guest that starts talking raises one OS notification. `talking` is the bridge's
/// memory of the previous event.
pub async fn follow_mic_guests<R: Runtime>(
    app: &AppHandle<R>,
    talking: &mut Vec<String>,
    payload: &serde_json::Value,
) {
    let current = mic_guests(payload);
    let started = started_talking(talking, &current);
    talking.clone_from(&current);
    let tray_app = app.clone();
    if let Err(error) = crate::ipc::run_blocking(move || {
        crate::tray::set_microphone_guests(&tray_app, current);
        Ok(())
    })
    .await
    {
        tracing::warn!(
            "updating the tray microphone line failed: {}",
            error.message
        );
    }
    for guest in started {
        let notify_app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::ipc::notifications::notify_remote_microphone(&notify_app, &guest);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol::{RdHostMicSink, RdHostMicState};

    #[test]
    fn host_replies_map_to_state_or_typed_errors() {
        let state = RdHostState {
            enabled: true,
            running: true,
            allow_input: true,
            allow_clipboard: false,
            sessions: Vec::new(),
            pending: Vec::new(),
            error: None,
            allow_microphone: false,
            mic: None,
        };
        let ok = DaemonResponse::RemoteDesktopHostState {
            state: state.clone(),
        };
        assert_eq!(state_from(ok).unwrap(), state);
        let typed = DaemonResponse::Error {
            message: "off".into(),
            code: Some("RD_HOST_DISABLED".into()),
            details: None,
        };
        assert_eq!(
            state_from(typed).unwrap_err().code,
            IpcErrorCode::Custom("RD_HOST_DISABLED".into())
        );
        let old = DaemonResponse::Error {
            message: "Malformed request".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            state_from(old).unwrap_err().code,
            IpcErrorCode::Custom("RD_UNSUPPORTED".into())
        );
    }

    fn mic_state(sink: RdHostMicSink) -> RdHostMicState {
        RdHostMicState {
            sink,
            active_guests: Vec::new(),
            installed_version: None,
            bundled_version: Some(1),
            installable: false,
            notice: None,
            daemon_outdated: false,
        }
    }

    fn host_state(allow_microphone: bool, mic: Option<RdHostMicState>) -> RdHostState {
        RdHostState {
            enabled: true,
            running: true,
            allow_input: true,
            allow_clipboard: true,
            sessions: Vec::new(),
            pending: Vec::new(),
            error: None,
            allow_microphone,
            mic,
        }
    }

    #[test]
    fn an_outdated_daemon_gets_the_update_notice_and_no_grant() {
        // An older daemon sends neither field; the GUI must not show a grant it would drop.
        let state = with_gui_mic(host_state(false, None), false, None);
        assert!(!state.allow_microphone);
        let mic = state.mic.expect("mic notice");
        assert!(mic.daemon_outdated && !mic.installable);
        assert_eq!(
            mic.notice.as_deref(),
            Some(mic_installer::DAEMON_OUTDATED_NOTICE)
        );
        assert_eq!(
            mic_daemon_outdated().code,
            IpcErrorCode::Custom("RD_MIC_DAEMON_OUTDATED".into())
        );
    }

    #[test]
    fn a_current_daemon_keeps_its_grant_and_gets_the_installer_state() {
        let state = with_gui_mic(
            host_state(true, Some(mic_state(RdHostMicSink::NotInstalled))),
            true,
            None,
        );
        assert!(state.allow_microphone);
        let mic = state.mic.expect("mic");
        assert_eq!(mic.sink, RdHostMicSink::NotInstalled);
        assert!(!mic.daemon_outdated);
        // No resource directory means no package to install from.
        assert!(!mic.installable);
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            assert!(mic.notice.is_some());
        } else {
            assert_eq!(mic.notice, None, "Linux hides the installer");
        }
    }

    /// The states host settings render in the UI QA page are this command's own replies: each
    /// fixture parses as `RdHostState` and serializes back unchanged.
    #[test]
    fn ui_mic_fixtures_match_the_host_state_contract() {
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../ui/src/devtools/fixtures/rd-host-mic-states.json"
        ))
        .expect("fixture json");
        for name in ["grantOff", "grantOn", "notInstalled", "inUse"] {
            let value = fixtures[name].clone();
            let state: RdHostState = serde_json::from_value(value.clone()).expect(name);
            assert_eq!(serde_json::to_value(&state).expect(name), value, "{name}");
        }
        assert!(
            !serde_json::from_value::<RdHostState>(fixtures["grantOff"].clone())
                .unwrap()
                .allow_microphone
        );
        let cancelled = ferryx_rd_host::virtual_mic::MicInstallError::Cancelled;
        assert_eq!(fixtures["installError"]["code"], cancelled.code());
        assert_eq!(fixtures["installError"]["message"], cancelled.to_string());
    }

    #[test]
    fn a_guest_raises_one_notification_per_start() {
        let payload = serde_json::json!({ "activeGuests": ["Air", "Phone"] });
        let current = mic_guests(&payload);
        assert_eq!(current, vec!["Air".to_owned(), "Phone".to_owned()]);
        assert_eq!(started_talking(&[], &current), current);
        // Still talking: no second notification.
        assert!(started_talking(&current, &current).is_empty());
        assert_eq!(
            started_talking(&["Air".to_owned()], &current),
            vec!["Phone".to_owned()]
        );
        assert!(mic_guests(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn host_state_serializes_camel_case() {
        let state = RdHostState {
            enabled: false,
            running: false,
            allow_input: true,
            allow_clipboard: true,
            sessions: vec![crate::daemon::protocol::RdHostSession {
                session_id: "s".into(),
                client_name: "Laptop".into(),
            }],
            pending: vec![crate::daemon::protocol::RdHostPending {
                request_id: "r".into(),
                client_name: "Phone".into(),
            }],
            error: None,
            allow_microphone: false,
            mic: None,
        };
        let value = serde_json::to_value(state).unwrap();
        assert_eq!(value["allowInput"], true);
        assert_eq!(value["allowMicrophone"], false);
        assert_eq!(value["sessions"][0]["sessionId"], "s");
        assert_eq!(value["pending"][0]["requestId"], "r");
        assert!(value["error"].is_null());
    }
}
