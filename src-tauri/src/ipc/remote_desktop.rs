//! Remote desktop viewer: thin `#[tauri::command]` shims and gateway-coupled contract tests.
//!
//! Viewer pipeline, transport, session registry, and state live in `ferryx_rd_viewer`.

/// Whether this build carries the remote desktop client.
#[tauri::command]
pub fn cmd_rd_supported() -> bool {
    cfg!(feature = "remote-desktop")
}

#[cfg(feature = "remote-desktop")]
pub use ferryx_rd_viewer::{
    transport, viewer, wire, RdCaptureMode, RdCaptureTarget, RdPage, RemoteDesktopState,
};

#[cfg(feature = "remote-desktop")]
pub mod mic;

/// Registered in `lib.rs` by full path so tauri's per-command macros resolve.
#[cfg(feature = "remote-desktop")]
pub mod commands {
    use std::sync::Arc;
    use tauri::ipc::{Channel, Response};
    use tauri::Manager;

    use super::wire::{
        RdDisplayMode, RdInputEvent, RdSessionMeta, RdSpecialKeyAction, RdStreamOptions,
    };
    use crate::ipc::display_refresh::DisplayRefreshInfo;
    use crate::ipc::error::IpcError;
    use crate::ipc::remote_desktop_media::RdAudioDeviceInfo;
    use crate::ipc::remote_desktop_stats::RdSessionStats;

    pub use ferryx_rd_viewer::commands::{
        build_wol_magic_packet, parse_mac_address, RdConnectOptions, RdConnectResponse,
        RdDownloadedFile, RdLogicalBounds, RdStreamOptionsUpdate, RdSurfaceAttachResponse,
        RdUploadedFile,
    };

    #[tauri::command]
    pub async fn cmd_rd_connect<R: tauri::Runtime>(
        window: tauri::Window<R>,
        host_id: String,
        options: Option<RdConnectOptions>,
        frames: Channel<Response>,
    ) -> Result<RdConnectResponse, IpcError> {
        let app = window.app_handle().clone();
        ferryx_rd_viewer::commands::connect(window, host_id, options, frames, move || {
            crate::ipc::ssh::get_ssh_store_path(&app)
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_input(
        rd_session_id: String,
        events: Vec<RdInputEvent>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::input(rd_session_id, events).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_input_capture<R: tauri::Runtime>(
        window: tauri::Window<R>,
        state: tauri::State<'_, super::RemoteDesktopState>,
        session_id: Option<String>,
        capture_shortcuts: bool,
        remap_cmd_to_ctrl: bool,
        fullscreen: Option<bool>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_input_capture(
            window,
            state.inner(),
            session_id,
            capture_shortcuts,
            remap_cmd_to_ctrl,
            fullscreen,
        )
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_read_local_clipboard() -> Result<String, IpcError> {
        ferryx_rd_viewer::commands::read_local_clipboard().await
    }

    #[tauri::command]
    pub async fn cmd_rd_write_local_clipboard(text: String) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::write_local_clipboard(text).await
    }

    #[tauri::command]
    pub async fn cmd_rd_stats(rd_session_id: String) -> Result<RdSessionStats, IpcError> {
        ferryx_rd_viewer::commands::stats(rd_session_id).await
    }

    #[tauri::command]
    pub async fn cmd_rd_display_refresh<R: tauri::Runtime>(
        window: tauri::Window<R>,
    ) -> Result<DisplayRefreshInfo, IpcError> {
        ferryx_rd_viewer::commands::display_refresh(window).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_options(
        rd_session_id: String,
        options: RdStreamOptionsUpdate,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_options(rd_session_id, options).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio(
        rd_session_id: String,
        muted: bool,
        volume: f32,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_audio(rd_session_id, muted, volume).await
    }

    #[tauri::command]
    pub async fn cmd_rd_list_audio_devices() -> Result<Vec<RdAudioDeviceInfo>, IpcError> {
        ferryx_rd_viewer::commands::list_audio_devices().await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio_device(
        rd_session_id: String,
        device_name: Option<String>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_audio_device(rd_session_id, device_name).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_mic(rd_session_id: String, enabled: bool) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_mic(rd_session_id, enabled).await
    }

    #[tauri::command]
    pub async fn cmd_rd_list_mic_devices() -> Result<Vec<RdAudioDeviceInfo>, IpcError> {
        ferryx_rd_viewer::commands::list_mic_devices().await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_mic_device(
        rd_session_id: String,
        device_name: Option<String>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_mic_device(rd_session_id, device_name).await
    }

    #[tauri::command]
    pub async fn cmd_rd_wake_on_lan(
        mac_address: String,
        broadcast_addr: Option<String>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::wake_on_lan(mac_address, broadcast_addr).await
    }

    #[tauri::command]
    pub async fn cmd_rd_clipboard_send(
        rd_session_id: String,
        text: String,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::clipboard_send(rd_session_id, text).await
    }

    #[tauri::command]
    pub async fn cmd_rd_take_control(
        rd_session_id: String,
    ) -> Result<ferryx_rd_viewer::commands::RdTakeControlResult, IpcError> {
        ferryx_rd_viewer::commands::take_control(rd_session_id).await
    }

    #[tauri::command]
    pub async fn cmd_rd_release_control(
        rd_session_id: String,
    ) -> Result<ferryx_rd_viewer::commands::RdReleaseControlResult, IpcError> {
        ferryx_rd_viewer::commands::release_control(rd_session_id).await
    }

    #[tauri::command]
    pub async fn cmd_rd_special_key(
        rd_session_id: String,
        action: RdSpecialKeyAction,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::special_key(rd_session_id, action).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_stream_options(
        rd_session_id: String,
        options: RdStreamOptions,
    ) -> Result<RdSessionMeta, IpcError> {
        ferryx_rd_viewer::commands::set_stream_options(rd_session_id, options).await
    }

    #[tauri::command]
    pub async fn cmd_rd_send_clipboard(
        rd_session_id: String,
        text: String,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::send_clipboard(rd_session_id, text).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio_muted(
        rd_session_id: String,
        muted: bool,
    ) -> Result<bool, IpcError> {
        ferryx_rd_viewer::commands::set_audio_muted(rd_session_id, muted).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_display_mode(
        rd_session_id: String,
        display_index: u8,
        mode: Option<RdDisplayMode>,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::set_display_mode(rd_session_id, display_index, mode).await
    }

    #[tauri::command]
    pub async fn cmd_rd_request_keyframe(rd_session_id: String) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::request_keyframe(rd_session_id).await
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_attach<R: tauri::Runtime>(
        window: tauri::Window<R>,
        rd_session_id: String,
        bounds: RdLogicalBounds,
    ) -> Result<RdSurfaceAttachResponse, IpcError> {
        ferryx_rd_viewer::commands::surface_attach(window, rd_session_id, bounds).await
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_update_bounds(
        rd_session_id: String,
        bounds: Option<RdLogicalBounds>,
        visible: bool,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::surface_update_bounds(rd_session_id, bounds, visible).await
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_detach(rd_session_id: String) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::surface_detach(rd_session_id).await
    }

    #[tauri::command]
    pub async fn cmd_rd_send_clipboard_image<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        rd_session_id: String,
        png_base64: Option<String>,
    ) -> Result<usize, IpcError> {
        ferryx_rd_viewer::commands::send_clipboard_image(rd_session_id, png_base64, || async move {
            Ok(crate::clipboard_image::read_clipboard_image_for_app(&app)
                .await?
                .map(|image| image.bytes))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_copy_clipboard_image<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        png_base64: String,
    ) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::copy_clipboard_image(png_base64, |png| async move {
            crate::clipboard_image::write_clipboard_image_png_for_app(&app, png).await
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_upload_file(
        daemon: tauri::State<'_, Arc<crate::daemon::client::DaemonClient>>,
        rd_session_id: String,
        file_name: String,
        data_base64: String,
    ) -> Result<RdUploadedFile, IpcError> {
        ferryx_rd_viewer::commands::upload_file(
            daemon.inner(),
            rd_session_id,
            file_name,
            data_base64,
        )
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_download_file<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        daemon: tauri::State<'_, Arc<crate::daemon::client::DaemonClient>>,
        rd_session_id: String,
        remote_path: String,
    ) -> Result<RdDownloadedFile, IpcError> {
        ferryx_rd_viewer::commands::download_file(&app, daemon.inner(), rd_session_id, remote_path)
            .await
    }

    #[tauri::command]
    pub async fn cmd_rd_disconnect(rd_session_id: String) -> Result<(), IpcError> {
        ferryx_rd_viewer::commands::disconnect(rd_session_id).await
    }
}

#[cfg(all(test, feature = "remote-desktop"))]
mod gateway_transport_tests {
    use std::sync::Arc;

    use super::transport::{map_client_error, RD_HOST_DISABLED};
    use crate::paired_host::client::ClientError;
    use crate::remote::remote_desktop::PAIR_ROUTE;
    use crate::remote::DevicePermission;

    /// C3 regression: with remote desktop hosting OFF on the far machine the pane must get a
    /// typed refusal instead of waiting. The gateway answers the pair route with 409 +
    /// RD_HOST_DISABLED before any socket upgrade, and the viewer's transport maps that 409
    /// to the same RD_HOST_DISABLED code the pane renders as "turned off". This drives the
    /// real gateway router and the real MachineClient, so a regression in either the route or
    /// the mapping fails here rather than showing up as a spinner in the GUI.
    #[test]
    fn a_disabled_host_refuses_the_pair_route_before_any_stream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let state = {
            let _context = rt.enter();
            Arc::new(crate::remote::state::RemoteGatewayState::new_with_paths(
                Arc::new(crate::terminal::TerminalService::default()),
                crate::worktree::WorkspaceRegistry::new(),
                Some(dir.path().join("remote-config.json")),
                Some(dir.path().join("remote-auth.json")),
            ))
        };
        // Explicitly turn remote desktop off so we verify the opt-out refusal path.
        state
            .remote_desktop
            .set(false, true, true, false)
            .expect("disable host");
        assert!(!state.remote_desktop.state().enabled);

        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .expect("bind gateway");
        let gateway = listener.local_addr().expect("gateway addr");
        let router = crate::remote::create_remote_router(Arc::clone(&state));
        let server = rt.spawn(async move { axum::serve(listener, router).await });

        let code = state
            .auth_manager
            .issue_test_grant(
                DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine pairing code");
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&code, "c3 disabled host")
            .expect("exchange pairing code");

        let started = std::time::Instant::now();
        let (status, body) = rt.block_on(async {
            let http = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("http client");
            let response = http
                .post(format!("http://{gateway}{PAIR_ROUTE}"))
                .bearer_auth(&token)
                .send()
                .await
                .expect("pair request");
            (
                response.status().as_u16(),
                response.bytes().await.expect("pair body").to_vec(),
            )
        });
        let elapsed = started.elapsed();
        assert_eq!(
            status,
            409,
            "disabled host must answer 409: {}",
            String::from_utf8_lossy(&body)
        );
        let refusal: serde_json::Value = serde_json::from_slice(&body).expect("refusal JSON");
        assert_eq!(
            refusal["code"], "RD_HOST_DISABLED",
            "typed refusal: {refusal}"
        );
        // Well inside the pane's 30 s budget: the refusal is immediate, not a timeout.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "refusal took {elapsed:?}, expected an immediate answer"
        );

        // The same refusal travels through the client's error mapping to the pane's code.
        let mut details = serde_json::Map::new();
        details.insert("httpStatus".into(), serde_json::json!(status));
        let client_error = ClientError {
            code: refusal["code"].as_str().unwrap_or_default().to_owned(),
            machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                code: refusal["code"].as_str().unwrap_or_default().to_owned(),
                message: refusal["message"].as_str().unwrap_or_default().to_owned(),
                retryable: false,
                request_id: String::new(),
                details,
            })),
            request_id: None,
            ambiguous: false,
        };
        assert_eq!(
            map_client_error(&client_error).code.to_string(),
            RD_HOST_DISABLED
        );

        server.abort();
    }
}

/// Live end-to-end session: real host, gateway routes and client bridge (ignored; needs a
/// capturable display).
#[cfg(all(test, feature = "remote-desktop"))]
#[path = "remote_desktop_live_tests.rs"]
mod live_tests;

#[cfg(test)]
#[path = "remote_desktop_contract_tests.rs"]
mod contract_tests;

#[cfg(feature = "remote-desktop")]
#[path = "remote_desktop_probe.rs"]
pub mod probe;
