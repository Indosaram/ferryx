//! Settings commands for the daemon-owned remote desktop host. The daemon holds the host, its
//! pairings and its consent queue; these commands only relay to it. Consent prompts arrive as the
//! daemon remote event `rd-host-consent` `{requestId, clientName}`, which the GUI's remote event
//! bridge re-emits as a Tauri event of the same name.

use crate::host_mic::{self as mic_installer, MicDriverAction};
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_daemon_protocol::protocol::{
    DaemonRemoteEvent, RdHostMicSink, RdHostState, REMOTE_DESKTOP_MIC_CAPABILITY,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use tauri::{AppHandle, Manager, Runtime};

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

pub async fn host_state<R: Runtime, L: DaemonLifecycle>(
    app: &AppHandle<R>,
    daemon: &DaemonClient<L>,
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
        resource_dir(app).as_deref(),
    ))
}

pub async fn host_set<R: Runtime, L: DaemonLifecycle>(
    app: &AppHandle<R>,
    daemon: &DaemonClient<L>,
    enabled: bool,
    allow_input: bool,
    allow_clipboard: bool,
    allow_microphone: Option<bool>,
    allow_agent_control: Option<bool>,
) -> Result<RdHostState, IpcError> {
    let mic_supported = daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await;
    // Preserve the daemon's current microphone grant when omitted on a mic-capable daemon;
    // keep it off on outdated daemons that cannot store microphone policy.
    let allow_microphone = match allow_microphone {
        Some(explicit) => explicit,
        None if mic_supported => {
            state_from(
                daemon
                    .send_request(DaemonRequest::RemoteDesktopHostGet)
                    .await?,
            )?
            .allow_microphone
        }
        None => false,
    };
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
                allow_agent_control,
            })
            .await?,
    )?;
    Ok(with_gui_mic(
        state,
        mic_supported,
        resource_dir(app).as_deref(),
    ))
}

/// Immediately stops any active agent control session on this host, releases all held inputs,
/// and drops the active driver lease.
pub async fn host_kick_agent<R: Runtime, L: DaemonLifecycle>(
    app: &AppHandle<R>,
    daemon: &DaemonClient<L>,
) -> Result<RdHostState, IpcError> {
    let mic_supported = daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await;
    let state = state_from(
        daemon
            .send_request(DaemonRequest::RemoteDesktopHostKickAgent)
            .await?,
    )?;
    Ok(with_gui_mic(
        state,
        mic_supported,
        resource_dir(app).as_deref(),
    ))
}

/// Resolves a pending remote desktop agent human-handoff request from the desktop UI.
pub async fn host_resolve_handoff<R: Runtime, L: DaemonLifecycle>(
    app: &AppHandle<R>,
    daemon: &DaemonClient<L>,
    request_id: Option<String>,
    outcome: Option<String>,
) -> Result<RdHostState, IpcError> {
    let mic_supported = daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await;
    let state = state_from(
        daemon
            .send_request(DaemonRequest::RemoteDesktopHostResolveHandoff {
                request_id,
                outcome,
            })
            .await?,
    )?;
    Ok(with_gui_mic(
        state,
        mic_supported,
        resource_dir(app).as_deref(),
    ))
}

/// Installs, updates or removes the virtual microphone behind the administrator prompt, then
/// has the daemon probe it again. Failures carry the typed `MIC_INSTALL_*` code; a dismissed
/// prompt is `MIC_INSTALL_CANCELLED` and changes nothing.
pub async fn host_mic_driver<R: Runtime, L: DaemonLifecycle>(
    app: &AppHandle<R>,
    daemon: &DaemonClient<L>,
    action: MicDriverAction,
) -> Result<RdHostState, IpcError> {
    if !daemon
        .supports_capability_or_false(REMOTE_DESKTOP_MIC_CAPABILITY)
        .await
    {
        return Err(mic_daemon_outdated());
    }
    let resources = resource_dir(app).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::Custom("MIC_INSTALL_PACKAGE_MISSING".into()),
            mic_installer::MISSING_PACKAGE_NOTICE,
        )
    })?;
    let blocking_resources = resources.clone();
    let outcome = run_blocking(move || Ok(mic_installer::run(action, &blocking_resources))).await?;
    // Probe again even after a failure: an update can fail after the old driver went away.
    let refresh = || async {
        state_from(
            daemon
                .send_request(DaemonRequest::RemoteDesktopHostMicRefresh)
                .await?,
        )
    };
    if let Err(error) = outcome {
        // The installer's typed failure outranks a failed re-probe.
        if let Err(probe) = refresh().await {
            tracing::warn!("probing the microphone again failed: {}", probe.message);
        }
        return Err(IpcError::new(
            IpcErrorCode::Custom(error.code().into()),
            error.to_string(),
        ));
    }
    let state = await_mic_state(
        action,
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(250),
        refresh,
    )
    .await?;
    Ok(with_gui_mic(state, true, Some(&resources)))
}

pub async fn host_respond<L: DaemonLifecycle>(
    daemon: &DaemonClient<L>,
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

/// Feeds one daemon event subscription's view of who is talking into `guests`: the `snapshot`
/// taken right after subscribing, every `rd-host-mic` event, and nobody once the stream ends.
/// Every event is also handed to `relay`.
pub async fn follow_mic_stream(
    snapshot: impl std::future::Future<Output = Vec<String>>,
    mut events: tokio::sync::mpsc::Receiver<DaemonRemoteEvent>,
    guests: &tokio::sync::mpsc::UnboundedSender<Vec<String>>,
    mut relay: impl FnMut(DaemonRemoteEvent),
) {
    // A send fails only when the app is shutting down and the follower is gone.
    let show = |current| {
        if guests.send(current).is_err() {
            tracing::debug!("the microphone follower has stopped");
        }
    };
    show(snapshot.await);
    while let Some(event) = events.recv().await {
        if event.event == ferryx_remote_rd_gateway::MIC_EVENT {
            show(mic_guests(&event.payload));
        }
        relay(event);
    }
    show(Vec::new());
}

/// Who the daemon says is talking now. Empty from a daemon without microphones.
pub async fn current_mic_guests<L: DaemonLifecycle>(daemon: &DaemonClient<L>) -> Vec<String> {
    match daemon
        .send_request(DaemonRequest::RemoteDesktopHostGet)
        .await
        .map_err(IpcError::from)
        .and_then(state_from)
    {
        Ok(state) => state.mic.map(|mic| mic.active_guests).unwrap_or_default(),
        Err(error) => {
            tracing::debug!("reading the microphone state failed: {}", error.message);
            Vec::new()
        }
    }
}

/// Probes until the virtual microphone shows the result of `action` or `deadline` passes:
/// a restarted audio service publishes its devices asynchronously. Returns the last state.
async fn await_mic_state<F>(
    action: MicDriverAction,
    deadline: std::time::Duration,
    interval: std::time::Duration,
    mut probe: impl FnMut() -> F,
) -> Result<RdHostState, IpcError>
where
    F: std::future::Future<Output = Result<RdHostState, IpcError>>,
{
    let end = tokio::time::Instant::now() + deadline;
    loop {
        let state = probe().await?;
        let settled = state.mic.as_ref().is_none_or(|mic| match action {
            MicDriverAction::Install => mic.sink == RdHostMicSink::Ready,
            MicDriverAction::Uninstall => matches!(
                mic.sink,
                RdHostMicSink::NotInstalled | RdHostMicSink::Unsupported
            ),
        });
        if settled || tokio::time::Instant::now() >= end {
            return Ok(state);
        }
        tokio::time::sleep(interval).await;
    }
}

/// Guests in `current` that were not talking before: each gets one notification.
fn started_talking(previous: &[String], current: &[String]) -> Vec<String> {
    current
        .iter()
        .filter(|guest| !previous.contains(guest))
        .cloned()
        .collect()
}

fn display_mic_guest(guest: &str) -> String {
    let clean_guest = ferryx_notify::sanitize_text(guest);
    if clean_guest.is_empty() {
        "A remote desktop guest".to_string()
    } else {
        clean_guest
    }
}

/// Sanitized display guest names that were talking in `previous` and are no longer
/// talking in `current`, deduplicated in encounter order.
fn stopped_talking(previous: &[String], current: &[String]) -> Vec<String> {
    let current_display: std::collections::HashSet<String> = current
        .iter()
        .map(|guest| display_mic_guest(guest))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut stopped = Vec::new();
    for guest in previous {
        let display = display_mic_guest(guest);
        if !current_display.contains(&display) && seen.insert(display.clone()) {
            stopped.push(display);
        }
    }
    stopped
}

/// Follows `rd-host-mic`: the tray shows who talks into this host's virtual microphone, and
/// every guest that starts talking raises one OS notification (withdrawn when that guest stops).
/// `talking` is the bridge's memory of the previous event.
pub async fn follow_mic_guests<R: Runtime>(
    app: &AppHandle<R>,
    talking: &mut Vec<String>,
    current: Vec<String>,
    actor: Option<&ferryx_desktop_notify::notification::DesktopNotificationActor>,
) {
    let started = started_talking(talking, &current);
    let stopped = stopped_talking(talking, &current);
    talking.clone_from(&current);
    let tray_app = app.clone();
    if let Err(error) = run_blocking(move || {
        ferryx_desktop_notify::tray::set_microphone_guests(&tray_app, current);
        Ok(())
    })
    .await
    {
        tracing::warn!(
            "updating the tray microphone line failed: {}",
            error.message
        );
    }
    if let Some(actor) = actor {
        for display_guest in stopped {
            actor.remove_system_notice(
                ferryx_notify::SystemNoticeKind::RemoteMicrophone,
                format!("mic:{display_guest}"),
            );
        }
        for guest in started {
            let display_guest = display_mic_guest(&guest);
            let body = ferryx_notify::truncate_text(
                &format!("{display_guest} is talking into Ferryx Microphone"),
                ferryx_notify::MAX_BODY_LEN,
            );
            actor.submit_system_notice(
                ferryx_notify::SystemNoticeKind::RemoteMicrophone,
                format!("mic:{display_guest}"),
                "Microphone in use".to_string(),
                body,
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_daemon_protocol::protocol::{RdHostMicSink, RdHostMicState};

    #[test]
    fn host_replies_map_to_state_or_typed_errors() {
        let state = RdHostState {
            enabled: true,
            running: true,
            allow_input: true,
            allow_clipboard: false,
            allow_agent_control: true,
            sessions: Vec::new(),
            pending: Vec::new(),
            error: None,
            allow_microphone: false,
            mic: None,
            agent_lease: None,
            agent_handoff: None,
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
            allow_agent_control: true,
            sessions: Vec::new(),
            pending: Vec::new(),
            error: None,
            allow_microphone,
            mic,
            agent_lease: None,
            agent_handoff: None,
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
        assert_eq!(
            stopped_talking(&current, &["Air".to_owned()]),
            vec!["Phone".to_owned()]
        );
        assert_eq!(
            stopped_talking(&current, &[]),
            vec!["Air".to_owned(), "Phone".to_owned()]
        );
        // Distinct raw strings mapping to the same fallback display name do not falsely withdraw.
        assert!(stopped_talking(&[" ".to_owned()], &["  ".to_owned()]).is_empty());
        assert_eq!(
            stopped_talking(&[" ".to_owned()], &[]),
            vec!["A remote desktop guest".to_owned()]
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
            allow_agent_control: true,
            sessions: vec![ferryx_daemon_protocol::protocol::RdHostSession {
                session_id: "s".into(),
                client_name: "Laptop".into(),
            }],
            pending: vec![ferryx_daemon_protocol::protocol::RdHostPending {
                request_id: "r".into(),
                client_name: "Phone".into(),
            }],
            error: None,
            allow_microphone: false,
            mic: None,
            agent_lease: None,
            agent_handoff: None,
        };
        let value = serde_json::to_value(state).unwrap();
        assert_eq!(value["allowInput"], true);
        assert_eq!(value["allowAgentControl"], true);
        assert_eq!(value["allowMicrophone"], false);
        assert_eq!(value["sessions"][0]["sessionId"], "s");
        assert_eq!(value["pending"][0]["requestId"], "r");
        assert!(value["error"].is_null());
    }

    fn event(name: &str, guests: &[&str]) -> ferryx_daemon_protocol::protocol::DaemonRemoteEvent {
        ferryx_daemon_protocol::protocol::DaemonRemoteEvent {
            event: name.into(),
            payload: serde_json::json!({ "activeGuests": guests }),
        }
    }

    #[tokio::test]
    async fn mic_stream_applies_the_snapshot_then_events_and_clears_when_it_ends() {
        let (events_tx, events) = tokio::sync::mpsc::channel(2);
        let (guests, mut seen) = tokio::sync::mpsc::unbounded_channel();
        events_tx
            .send(event(ferryx_remote_rd_gateway::MIC_EVENT, &["b"]))
            .await
            .expect("send");
        drop(events_tx);
        let mut relayed = 0;
        follow_mic_stream(async { vec!["a".to_owned()] }, events, &guests, |_| {
            relayed += 1
        })
        .await;
        assert_eq!(relayed, 1);
        assert_eq!(seen.recv().await, Some(vec!["a".to_owned()]));
        assert_eq!(seen.recv().await, Some(vec!["b".to_owned()]));
        assert_eq!(seen.recv().await, Some(Vec::new()));
    }

    #[tokio::test]
    async fn mic_install_refresh_waits_for_the_device_until_the_deadline() {
        use std::time::Duration;
        let mut probes = 0;
        let state = await_mic_state(
            MicDriverAction::Install,
            Duration::from_secs(30),
            Duration::from_millis(1),
            || {
                probes += 1;
                let sink = if probes < 3 {
                    RdHostMicSink::NotInstalled
                } else {
                    RdHostMicSink::Ready
                };
                async move { Ok(host_state(false, Some(mic_state(sink)))) }
            },
        )
        .await
        .expect("state");
        assert_eq!(probes, 3);
        assert_eq!(state.mic.expect("mic").sink, RdHostMicSink::Ready);
        let state = await_mic_state(
            MicDriverAction::Uninstall,
            Duration::ZERO,
            Duration::from_millis(1),
            || async { Ok(host_state(false, Some(mic_state(RdHostMicSink::Ready)))) },
        )
        .await
        .expect("state");
        assert_eq!(state.mic.expect("mic").sink, RdHostMicSink::Ready);
    }
}
