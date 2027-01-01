//! The phone app's native cores behind one UniFFI interface.
//!
//! Two apps call the same code. `mobile/src-tauri` links this crate and wraps the core modules in
//! Tauri commands. The React Native app calls [`api`] through the bindings that
//! `uniffi-bindgen-react-native` generates (0.31.0-8, the release that matches the pinned
//! `uniffi`).
//!
//! # Start
//!
//! Android has to call `com.ferryx.core.RustContext.nativeInitialize(applicationContext)` before
//! anything else in this library, best in `Application.onCreate`: a messaging service, a worker or
//! a car screen can start the process without an activity. The call may be repeated. Until then
//! each call that needs the context fails with a typed error. The `external fun`s of `PushBridge`
//! take a context and do the same on their own. iOS needs no such call.
//!
//! # What JavaScript gets
//!
//! - **Tunnels**: [`api::open_tunnel`] (direct or relay) and [`api::open_tunnel_over`] (a transport
//!   JavaScript owns, such as a WebRTC data channel) give a [`tunnel::Tunnel`] of decrypted bytes
//!   once the pinned machine key has answered. [`api::probe_direct_route`],
//!   [`api::forget_machine_key`] and [`api::attach_public_key`] go with them.
//! - **Loopback proxies**: `start_preview` and `start_media_stream` with their counterparts. Both
//!   listen on `127.0.0.1` only, each behind its own secret.
//! - **Secrets** ([`biometric`]): `secret_list_names`, `secret_save`, `secret_delete` and
//!   `secret_approve_and_seal`; the plaintext never comes back to JavaScript.
//!   `vault_approver_create` and `vault_approver_sign` never export the signing key.
//! - **Push seal**: [`api::ensure_push_seal_key`]. Unsealing belongs to the notification code of
//!   the platform, which works without JavaScript.
//! - **Car and Live Voice**: `sync_car_credentials`, `clear_car_credentials` and the four Live
//!   Voice calls.
//! - **Mail**: [`api::launch_mail`] gives the one [`api::Mail`]. The app implements
//!   [`mail::shell::MailShell`] for the share sheet and the push permission.
//! - **Upgrade store** ([`upgrade_store`]): the values that survive replacing one app by the other.
//!   `upgrade_store_open` and `upgrade_store_finish_import` start it.
//! - [`api::x25519`], for the crypto port of the shared TypeScript core.
//!
//! Errors are enums, one per area; those of mail and the car carry their code as a field. Every call
//! that can block is asynchronous and runs on the crate's own [`runtime`].
//!
//! # What native code calls
//!
//! The app delegate on iOS calls `ferryx_push_register_refresh_task` before the app finishes
//! launching, `ferryx_push_store_token` and `ferryx_push_handle_signal` (`push::ios`); CarPlay
//! calls `ferryx_car_*` (`car_bridge::ffi_ios`). On Android `com.ferryx.mobile.PushBridge` and
//! `com.ferryx.mobile.auto.CarRustBridge` keep the names of their `external fun`s. The Kotlin classes
//! this library calls also keep their names in `com.ferryx.mobile`: `BiometricSecretBridge`,
//! `MailKeystoreBridge`, `MailAuthBridge`, `MailNoticeBridge`, `MailPeriodicWork`, `FcmTokenSource`,
//! `NotificationTapBridge`, `auto.CarCredentialsStore` and `auto.LiveVoiceForegroundService`.

uniffi::setup_scaffolding!();

/// `Debug` for a type that holds secrets or private text: the `show` fields print, the `hide`
/// fields only by name, and any other field not at all.
macro_rules! redacted_debug {
    ($type:ident { show: [$($shown:ident),*], hide: [$($hidden:ident),+] }) => {
        impl std::fmt::Debug for $type {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter
                    .debug_struct(stringify!($type))
                    $(.field(stringify!($shown), &self.$shown))*
                    $(.field(stringify!($hidden), &{
                        let _ = &self.$hidden;
                        "<redacted>"
                    }))+
                    .finish_non_exhaustive()
            }
        }
    };
}

#[cfg(target_os = "android")]
pub mod android;
pub mod api;
pub mod attach_bridge;
pub mod biometric;
pub mod car_bridge;
pub mod mail;
pub mod media_proxy;
pub mod platform;
pub mod preview_proxy;
pub mod push;
pub mod push_seal;
pub mod runtime;
pub mod tunnel;
pub mod upgrade_store;

#[cfg(test)]
mod debug_redaction_tests {
    use crate::car_bridge::credentials::{CachedDeviceToken, CarCredentials};
    use crate::mail::alerts::{extension::ExtensionAccount, watches::Provider};
    use crate::media_proxy::MediaStreamStarted;
    use crate::preview_proxy::StartedPreview;
    use crate::push::{registration::PushToken, signal::MailSignal};

    #[test]
    fn debug_output_names_no_secret() {
        let secret = || "s3cr3t-value".to_string();
        let printed = [
            format!(
                "{:?}",
                ExtensionAccount {
                    account_id: "account".into(),
                    provider: Provider::Gmail,
                    handle: secret(),
                    client_id: secret(),
                    client_secret: secret(),
                    refresh_token: secret(),
                    decisions: Default::default(),
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::hosts::HostWatchRequest {
                    account_email: secret(),
                    phone_account_id: "account".into(),
                    mailbox_handle: secret(),
                    relay_url: "https://relay".into(),
                    capability: secret(),
                }
            ),
            format!(
                "{:?}",
                crate::mail::inbound::InboundCompose {
                    mailto: Some(secret()),
                    text: Some(secret()),
                    files: Vec::new(),
                    refused: vec![secret()],
                }
            ),
            format!(
                "{:?}",
                crate::mail::notices::ScheduledNotice {
                    id: "id".into(),
                    due_at_ms: 1,
                    title: secret(),
                    body: secret(),
                }
            ),
            format!(
                "{:?}",
                crate::mail::inbound::InboundFile {
                    filename: secret(),
                    data: secret(),
                }
            ),
            format!(
                "{:?}",
                crate::mail::arrivals::SlotAlert {
                    title: secret(),
                    body: secret(),
                    count: 1,
                    silent: false,
                }
            ),
            format!(
                "{:?}",
                crate::mail::arrivals::Slot {
                    id: "slot".into(),
                    handle: Some(secret()),
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::PhoneMailbox {
                    handle: Some(secret()),
                    collapse_id: "collapse".into(),
                    fast: false,
                    watch_state: None,
                    watch_state_num: 0,
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::watches::Watch {
                    provider: Provider::Gmail,
                    handle: Some(secret()),
                    subscription_id: None,
                    expires_at: None,
                    watched_at: 0,
                    needs_app: false,
                    held_elsewhere: false,
                    removing: false,
                    sole: false,
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::settings::AlertChange {
                    problem: None,
                    revoked_handle: Some(secret()),
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::settings::ChosenComputer {
                    key: "key".into(),
                    label: "label".into(),
                    handle: Some(secret()),
                }
            ),
            format!(
                "{:?}",
                crate::mail::alerts::settings::AccountAlert {
                    account_id: "account".into(),
                    email: secret(),
                    provider: "gmail".into(),
                    mode: Default::default(),
                    preview: Default::default(),
                    state: crate::mail::alerts::settings::AlertState::Off,
                    reason: None,
                    last_checked: None,
                    computer: None,
                    removal_pending: false,
                    fast: None,
                }
            ),
            format!(
                "{:?}",
                CarCredentials::Direct {
                    base_url: "https://host".into(),
                    token: secret(),
                    label: None,
                }
            ),
            format!(
                "{:?}",
                CachedDeviceToken {
                    machine_id: "m1".into(),
                    enrollment_epoch: "1".into(),
                    device_token: secret(),
                    relay_origin: "https://relay".into(),
                    machine_attach_public_key: "key".into(),
                }
            ),
            format!(
                "{:?}",
                PushToken {
                    token: secret(),
                    sandbox: false,
                    registered: true,
                }
            ),
            format!("{:?}", MailSignal::RegistrationNonce { nonce: secret() }),
            format!(
                "{:?}",
                MediaStreamStarted {
                    stream_id: "stream".into(),
                    port: 1,
                    url: secret(),
                }
            ),
            format!(
                "{:?}",
                StartedPreview {
                    site_id: "site".into(),
                    port: 1,
                    host: "127.0.0.1:1".into(),
                    url: secret(),
                }
            ),
        ];
        for text in printed {
            assert!(!text.contains("s3cr3t"), "{text}");
        }
    }
}
