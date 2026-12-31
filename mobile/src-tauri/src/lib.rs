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
/// way and never exports the signing key. `mail` hosts the phone's own mail engine; its commands
/// need the per-launch token the `ferryx-mail` protocol serves to the app origin only.
///
/// The logic behind these modules is `crates/ferryx-mobile-ffi`, which the React Native app calls
/// too; here are the Tauri commands and events around it.
mod android_notify;
mod apns;
mod attach_bridge;
mod biometric;
mod car_bridge;
mod carplay_credentials;
mod haptics;
mod mail;
mod media_proxy;
mod preview_proxy;
mod share;
mod upgrade_store;
#[cfg(target_os = "ios")]
use ferryx_mobile_ffi::push;
use ferryx_mobile_ffi::push_seal;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Manager;

    let mail = mail::commands::app_host().expect("the OS random generator is unavailable");
    let mail_protocol = std::sync::Arc::clone(&mail);
    // Before the app finishes launching; `setup` can run later than that with scenes.
    #[cfg(target_os = "ios")]
    push::ios::register_refresh_task();
    let builder = tauri::Builder::default();
    #[cfg(mobile)]
    let builder = builder.plugin(tauri_plugin_barcode_scanner::init());
    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(mail::inbound_plugin())
        .manage(std::sync::Arc::clone(&mail))
        .register_uri_scheme_protocol(mail::gate::SCHEME, move |context, request| {
            let mut allowed = vec![mail::gate::APP_ORIGIN.to_string()];
            // `tauri dev` loads the UI from the dev server instead of the bundle.
            if tauri::is_dev() {
                if let Some(url) = &context.app_handle().config().build.dev_url {
                    allowed.push(url.origin().ascii_serialization());
                }
            }
            mail_protocol.token().respond(&request, &allowed)
        })
        // A reloaded page cannot unsubscribe what its predecessor subscribed.
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
                webview
                    .state::<std::sync::Arc<mail::commands::MailHost>>()
                    .events
                    .clear();
            }
        })
        .on_window_event(|_window, _event| {
            #[cfg(mobile)]
            {
                let mail = _window.state::<std::sync::Arc<mail::commands::MailHost>>();
                match _event {
                    tauri::WindowEvent::Suspended => mail::commands::on_background(&mail),
                    // iOS reports a return from an inactive state only as focus.
                    tauri::WindowEvent::Resumed | tauri::WindowEvent::Focused(true) => {
                        mail::commands::on_foreground(&mail)
                    }
                    _ => {}
                }
            }
        })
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
            media_proxy::media_stream_start,
            media_proxy::media_stream_stop,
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
            haptics::trigger_haptic,
            upgrade_store::upgrade_store_rules,
            upgrade_store::upgrade_store_sync,
            upgrade_store::upgrade_store_record,
            upgrade_store::upgrade_store_put_blob,
            upgrade_store::upgrade_store_blob,
            upgrade_store::upgrade_store_settle,
            mail::cmd_mail_call,
            mail::cmd_mail_take_inbound,
            mail::cmd_mail_status,
            mail::cmd_mail_subscribe,
            mail::cmd_mail_unsubscribe,
            mail::cmd_mail_open_attachment,
            mail::cmd_mail_save_attachment,
            mail::cmd_mail_share_attachment,
            mail::cmd_mail_read_attachment,
            mail::cmd_mail_reset,
            mail::cmd_mail_notice_sync,
            mail::cmd_mail_notice_outbox_text,
            mail::cmd_mail_oauth_start,
            mail::cmd_mail_oauth_cancel,
            mail::cmd_mail_google_id_token,
            mail::cmd_mail_graph_alerts_consent,
            mail::cmd_mail_alerts_attention,
            mail::cmd_mail_alerts_host_select,
            mail::cmd_mail_alerts_host_remove,
            mail::cmd_mail_alerts_delivery,
            mail::cmd_mail_oauth_take_failure,
            mail::cmd_mail_push_enable,
            mail::cmd_mail_alert_overview,
            mail::cmd_mail_alert_set,
            mail::cmd_mail_alert_computer,
            mail::cmd_mail_alert_fast,
            mail::cmd_mail_alert_open_settings
        ])
        .setup(move |app| {
            apns::remember_app(app.handle().clone());
            // Register with APNs at launch so the token exists before the user opens Settings:
            // the delegate callbacks are what mint it, and a token that only appears after a
            // gesture leaves the first alerts after enabling silently undeliverable. iOS shows
            // the permission prompt on its own schedule; registration itself needs no gesture.
            #[cfg(target_os = "ios")]
            apns::register_at_launch(app.handle().clone());
            // The mail engine, the alerts and TLS read the application context from here on.
            #[cfg(target_os = "android")]
            {
                let ctx = ndk_context::android_context();
                // SAFETY: tao fills ndk-context with the process JavaVM and a global reference to
                // the application context before the app starts.
                unsafe {
                    ferryx_mobile_ffi::android::initialize_from_raw(ctx.vm(), ctx.context())
                }?;
            }
            mail.attach_shell(std::sync::Arc::new(mail::Shell(app.handle().clone())));
            #[cfg(target_os = "ios")]
            let in_background = mail::lifecycle_ios::launched_in_background();
            #[cfg(not(target_os = "ios"))]
            let in_background = false;
            mail::commands::on_launch(&mail, in_background);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("failed to run Ferryx mobile");
}
