/// Mobile is a remote companion. It never starts the desktop PTY daemon and never exposes desktop
/// filesystem/terminal commands to web content. The one listener it binds is the companion-only
/// dev-server preview (`preview_proxy`): loopback `127.0.0.1:0` only, each connection carried over
/// an authenticated end-to-end Noise IK stream (`attach_bridge`, `crates/ferryx-attach-core`) to
/// the machine's `/api/v1/tunnel/tcp?preview=true&host=127.0.0.1&port=<target_port>`, which reaches
/// only that machine's own loopback.
/// The other native capabilities are opening https/mailto links in the system handler (privacy
/// policy, support mail, scoped in capabilities/mobile.json), `share_text_file`, the supervisor
/// transcript export (iOS share sheet, Android system save dialog; there is no browser download
/// handler in this shell),
/// APNs registration (an iOS WKWebView has no `PushManager`), notification tap deep links and the
/// iOS screen-capture state (`apns`, `android_notify`), and the native direct-route probe. The
/// biometric secret store (`biometric`) unlocks and seals a saved secret entirely in Rust and
/// hands the webview only the sealed envelope; its `approver` half signs vault approvals the same
/// way and never exports the signing key.
mod android_notify;
mod apns;
mod attach_bridge;
mod biometric;
mod car_bridge;
mod carplay_credentials;
mod haptics;
mod preview_proxy;
mod push_seal;
mod share;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            share::share_text_file,
            apns::request_push_permission,
            apns::cmd_mobile_ensure_push_seal_key,
            apns::cmd_mobile_reset_push_seq_ledger,
            apns::take_pending_notification_url,
            apns::get_screen_captured,
            attach_bridge::get_client_attach_public_key,
            attach_bridge::native_direct_probe,
            attach_bridge::clear_machine_attach_pin,
            preview_proxy::preview_start,
            preview_proxy::preview_stop,
            preview_proxy::preview_stop_all,
            preview_proxy::preview_list,
            preview_proxy::preview_supply_ticket,
            biometric::secret_list_names,
            biometric::secret_save,
            biometric::secret_delete,
            biometric::secret_approve_and_seal,
            biometric::approver::vault_approver_create,
            biometric::approver::vault_approver_sign,
            carplay_credentials::write_carplay_credentials,
            carplay_credentials::clear_carplay_credentials,
            car_bridge::sync_car_credentials,
            car_bridge::clear_car_credentials,
            car_bridge::native_live_audio_start,
            car_bridge::native_live_audio_barge_in,
            car_bridge::native_live_audio_set_muted,
            car_bridge::native_live_audio_stop,
            haptics::trigger_haptic
        ])
        .setup(|app| {
            apns::remember_app(app.handle().clone());
            // Register with APNs at launch so the token exists before the user opens Settings:
            // the delegate callbacks are what mint it, and a token that only appears after a
            // gesture leaves the first alerts after enabling silently undeliverable. iOS shows
            // the permission prompt on its own schedule; registration itself needs no gesture.
            #[cfg(target_os = "ios")]
            apns::register_at_launch(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("failed to run Ferryx mobile");
}
