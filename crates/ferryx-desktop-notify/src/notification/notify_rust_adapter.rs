//! Windows/Linux native notification delivery & click routing via `notify-rust`.
//!
//! Unifies ALL Windows and Linux notifications (targeted alerts as well as
//! targetless test probes) through a single `notify-rust` path:
//! - On Linux, notifications run on a dedicated single-thread Tokio runtime with
//!   `LocalSet` (never spawning `zbus::block_on` on main Tokio async workers)
//!   and `WaiterRegistry` cancels superseded/withdrawn banners over D-Bus.
//! - On Windows, notifications use `detect_windows_app_id` (supporting
//!   `FERRYX_AUMID`, MSIX `PackageFamilyName`, and Start-Menu packaged checks),
//!   drive click waiters through a bounded worker runtime registered in
//!   `WaiterRegistry`, and withdraw via WinRT `ToastNotificationManager::History()`.

use super::activation::{route_activation, ActivationAction, NotificationActivations};
use super::model::{
    notification_identifier_for_target, NotificationContent, NotificationPlatform,
    NotificationSound, NotificationTarget,
};
use super::waiter_registry;
use ferryx_notify::NavigationTarget;
#[cfg(target_os = "linux")]
use notify_rust::Notification;
#[cfg(any(target_os = "linux", test))]
use notify_rust::NotificationResponse;
use std::sync::{Arc, OnceLock};

/// Canonical default-action identifier registered on every routed notification.
#[cfg(any(target_os = "linux", test))]
const DEFAULT_ACTION_ID: &str = "default";

/// Windows toast group identifier used for both `ToastNotification::SetGroup`
/// and Action Center withdrawal (`ToastNotificationHistory::RemoveGroupedTagWithId`).
#[cfg(target_os = "windows")]
const WINDOWS_TOAST_GROUP: &str = "ferryx";

/// Fallback AppUserModelID matching `tauri-winrt-notification` when running an
/// unregistered dev binary without a Start-Menu shortcut or `FERRYX_AUMID`.
#[cfg(target_os = "windows")]
const POWERSHELL_FALLBACK_APP_ID: &str =
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

/// How long a banner left in the notification list stays clickable. A day bounds waiters whose
/// server never reports a close.
#[cfg(target_os = "linux")]
const LINUX_WAITER_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

#[cfg(target_os = "windows")]
const WINDOWS_WAITER_QUEUE_CAP: usize = 256;

/// How long a toast left in Action Center stays clickable.
#[cfg(target_os = "windows")]
const WINDOWS_WAITER_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Matches `<Application Id="Ferryx" ...>` in `src-tauri/windows/msix/AppxManifest.xml`.
pub const MSIX_APPLICATION_ID: &str = "Ferryx";

/// Sound name that asks Windows for the platform default alert.
pub(crate) const DEFAULT_SOUND_NAME: &str = "Default";

fn waiter_registry() -> &'static waiter_registry::WaiterRegistry {
    static REGISTRY: OnceLock<waiter_registry::WaiterRegistry> = OnceLock::new();
    REGISTRY.get_or_init(waiter_registry::WaiterRegistry::new)
}

#[derive(Clone)]
enum RoutedTarget {
    Navigation(NavigationTarget),
    Legacy(NotificationTarget),
}

impl RoutedTarget {
    fn to_json(&self) -> String {
        match self {
            Self::Navigation(nav) => serde_json::to_string(nav).unwrap_or_default(),
            Self::Legacy(target) => serde_json::to_string(target).unwrap_or_default(),
        }
    }
}

#[derive(Clone)]
struct RoutedPayload {
    target: RoutedTarget,
    attention_key: Option<ferryx_notify::AttentionKey>,
}

impl RoutedPayload {
    fn target_json(&self) -> String {
        self.target.to_json()
    }

    fn attention_key_json(&self) -> Option<String> {
        self.attention_key
            .as_ref()
            .and_then(|key| serde_json::to_string(key).ok())
    }
}

/// Resolves the [`WaiterRegistry`] key and optional click-routing payload for `content`.
///
/// Any notification carrying a non-empty `stable_tag` yields a waiter key even when
/// targetless (`payload: None`) so Linux can withdraw and replace banners without stacking.
fn waiter_registration(
    content: &NotificationContent,
) -> Option<((String, String), Option<RoutedPayload>)> {
    let target = if let Some(nav) = &content.navigation_target {
        Some(RoutedTarget::Navigation(nav.clone()))
    } else {
        content.target.clone().map(RoutedTarget::Legacy)
    };
    let payload = target.map(|target| RoutedPayload {
        target,
        attention_key: content.attention_key.clone(),
    });

    let key = if let Some(tag) = content
        .stable_tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tag_waiter_key(tag)
    } else if let Some(target) = &content.target {
        target.fence_key()
    } else {
        return None;
    };

    Some((key, payload))
}

fn tag_waiter_key(tag: &str) -> (String, String) {
    ("tag".to_string(), tag.to_string())
}

#[cfg(target_os = "linux")]
struct LinuxClickWaiterJob {
    handle: notify_rust::NotificationHandle,
    key: (String, String),
    token: u64,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
    payload: Option<RoutedPayload>,
    activations: Arc<NotificationActivations>,
}

#[cfg(target_os = "linux")]
fn linux_waiter_sender(
) -> Result<&'static tokio::sync::mpsc::UnboundedSender<LinuxClickWaiterJob>, String> {
    static SENDER: OnceLock<
        Result<tokio::sync::mpsc::UnboundedSender<LinuxClickWaiterJob>, String>,
    > = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<LinuxClickWaiterJob>();
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
            std::thread::Builder::new()
                .name("ferryx-notify-click".into())
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => {
                            let _ = ready_tx.send(Ok(()));
                            runtime
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    runtime.block_on(local.run_until(async move {
                        while let Some(job) = rx.recv().await {
                            tokio::task::spawn_local(async move {
                                let wait_handle = &job.handle;
                                let close_handle = &job.handle;
                                let wait_fut = async move {
                                    let mut captured = None;
                                    let waited = tokio::time::timeout(
                                        LINUX_WAITER_TTL,
                                        wait_handle.wait_for_action_async(|response| {
                                            captured = Some(classify_action(response));
                                        }),
                                    )
                                    .await;
                                    if waited.is_err() {
                                        // Nothing listens or can withdraw it from here on.
                                        wait_handle.close_async().await;
                                    }
                                    captured
                                };
                                let close_fut = move || async move {
                                    close_handle.close_async().await;
                                };
                                let outcome = waiter_registry::drive_cancellable_waiter(
                                    waiter_registry(),
                                    job.key.clone(),
                                    job.token,
                                    wait_fut,
                                    close_fut,
                                    job.cancel_rx,
                                )
                                .await;
                                if let waiter_registry::WaiterOutcome::Action(Some(action)) =
                                    outcome
                                {
                                    if let Some(payload) = &job.payload {
                                        route_payload(action, payload, job.activations.as_ref());
                                    }
                                }
                            });
                        }
                    }));
                })
                .map_err(|error| error.to_string())?;
            ready_rx.recv().map_err(|_| {
                "notification click waiter thread exited before starting".to_string()
            })??;
            Ok(tx)
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[cfg(target_os = "windows")]
struct WindowsClickWaiterJob {
    toast: windows::UI::Notifications::ToastNotification,
    resp_rx: tokio::sync::oneshot::Receiver<ActivationAction>,
    key: (String, String),
    token: u64,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
    payload: RoutedPayload,
    activations: Arc<NotificationActivations>,
}

/// Bounded async click-waiter runtime on Windows backed by WinRT event callbacks
/// (no blocking OS threads).
#[cfg(target_os = "windows")]
fn windows_waiter_sender(
) -> Result<&'static tokio::sync::mpsc::Sender<WindowsClickWaiterJob>, String> {
    static SENDER: OnceLock<Result<tokio::sync::mpsc::Sender<WindowsClickWaiterJob>, String>> =
        OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (tx, mut rx) =
                tokio::sync::mpsc::channel::<WindowsClickWaiterJob>(WINDOWS_WAITER_QUEUE_CAP);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
            std::thread::Builder::new()
                .name("ferryx-notify-win-click".into())
                .spawn(move || {
                    let _com = init_windows_com();
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => {
                            let _ = ready_tx.send(Ok(()));
                            runtime
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    runtime.block_on(local.run_until(async move {
                        while let Some(job) = rx.recv().await {
                            tokio::task::spawn_local(async move {
                                // Retain `toast` across the full waiter lifetime so Action
                                // Center clicks after `ToastDismissalReason::TimedOut` still
                                // deliver `Activated`.
                                let WindowsClickWaiterJob {
                                    toast,
                                    resp_rx,
                                    key,
                                    token,
                                    cancel_rx,
                                    payload,
                                    activations,
                                } = job;
                                let wait_fut = async move {
                                    tokio::time::timeout(WINDOWS_WAITER_TTL, resp_rx)
                                        .await
                                        .ok()
                                        .and_then(|res| res.ok())
                                };
                                // No-op close: `withdraw_by_tag` already removes synchronously
                                // in `banner_rx` order, and `notifier.Show` atomically replaces
                                // any existing toast sharing `(tag, group)`.
                                let close_fut = || async {};
                                let outcome = waiter_registry::drive_cancellable_waiter(
                                    waiter_registry(),
                                    key,
                                    token,
                                    wait_fut,
                                    close_fut,
                                    cancel_rx,
                                )
                                .await;
                                drop(toast);
                                if let waiter_registry::WaiterOutcome::Action(Some(action)) =
                                    outcome
                                {
                                    route_payload(action, &payload, activations.as_ref());
                                }
                            });
                        }
                    }));
                })
                .map_err(|error| error.to_string())?;
            ready_rx.recv().map_err(|_| {
                "windows notification click waiter thread exited before starting".to_string()
            })??;
            Ok(tx)
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[cfg(any(target_os = "windows", test))]
fn windows_toast_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.encode_utf16().count() <= 64 {
        return trimmed.to_string();
    }
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in trimmed.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(0x9e);
    }
    format!("fx.{h1:016x}{h2:016x}")
}

#[cfg(any(target_os = "windows", test))]
fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(target_os = "windows", test))]
fn build_windows_toast_xml(
    content: &NotificationContent,
    has_action: bool,
    silent: bool,
) -> String {
    let title = escape_xml(&content.title);
    let body = escape_xml(&content.body);
    let actions = if has_action {
        r#"<actions><action content="Open" arguments="default" activationType="foreground"/></actions>"#
    } else {
        ""
    };
    let audio = if silent {
        r#"<audio silent="true"/>"#
    } else {
        r#"<audio src="ms-winsoundevent:Notification.Default"/>"#
    };
    format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{title}</text><text>{body}</text></binding></visual>{actions}{audio}</toast>"#
    )
}

#[cfg(target_os = "windows")]
struct WindowsComGuard(bool);

#[cfg(target_os = "windows")]
impl Drop for WindowsComGuard {
    fn drop(&mut self) {
        if self.0 {
            #[link(name = "ole32")]
            unsafe extern "system" {
                fn CoUninitialize();
            }
            // SAFETY: balances a successful `CoInitializeEx` (`S_OK` or `S_FALSE`) on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn init_windows_com() -> WindowsComGuard {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
    }
    const COINIT_MULTITHREADED: u32 = 0x0;
    // SAFETY: Calling CoInitializeEx(MTA) is safe on worker threads; S_OK (0) and S_FALSE (1)
    // require a matching `CoUninitialize`, while `RPC_E_CHANGED_MODE` does not.
    let hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_MULTITHREADED) };
    WindowsComGuard(hr == 0 || hr == 1)
}

#[cfg(target_os = "windows")]
fn remove_windows_toast_from_history(tag: &str, app_id: Option<&str>) {
    use windows::core::HSTRING;
    use windows::UI::Notifications::ToastNotificationManager;

    let _com = init_windows_com();
    let Ok(history) = ToastNotificationManager::History() else {
        return;
    };
    let normalized_tag = windows_toast_tag(tag);
    if normalized_tag.is_empty() {
        return;
    }
    let tag_h = HSTRING::from(normalized_tag);
    let group_h = HSTRING::from(WINDOWS_TOAST_GROUP);
    let effective_id = app_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(POWERSHELL_FALLBACK_APP_ID);
    let id_h = HSTRING::from(effective_id);
    let _ = history.RemoveGroupedTagWithId(&tag_h, &group_h, &id_h);
    if app_id.is_some() {
        let _ = history.RemoveGroupedTag(&tag_h, &group_h);
        let _ = history.Remove(&tag_h);
    }
}

/// Alert fields a platform backend needs to honour the user's sound setting.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SoundPolicy {
    sound_name: Option<&'static str>,
    suppress: bool,
}

#[cfg(any(target_os = "linux", test))]
fn sound_policy(sound: NotificationSound, platform: NotificationPlatform) -> SoundPolicy {
    match (sound, platform) {
        (NotificationSound::System, NotificationPlatform::Windows) => SoundPolicy {
            sound_name: Some(DEFAULT_SOUND_NAME),
            suppress: false,
        },
        (NotificationSound::Silent, NotificationPlatform::Linux) => SoundPolicy {
            sound_name: None,
            suppress: true,
        },
        _ => SoundPolicy {
            sound_name: None,
            suppress: false,
        },
    }
}

/// Resolves the Windows AppUserModelID for toast delivery:
/// - MSIX Store installs: `<PackageFamilyName>!Ferryx`
/// - Packaged NSIS/MSI installs: `bundle_id` (`com.ferryx.app`, registered on Start-Menu `.lnk`)
/// - Dev builds: `None` (no registered shortcut)
pub fn resolve_windows_app_id(
    bundle_id: &str,
    package_family_name: Option<&str>,
    is_dev: bool,
) -> Option<String> {
    if let Some(pfn) = package_family_name.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("{pfn}!{MSIX_APPLICATION_ID}"));
    }
    if is_dev {
        return None;
    }
    let trimmed = bundle_id.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Pure resolver combining `FERRYX_AUMID`, MSIX PFN, `cfg!(debug_assertions)`, and Start-Menu shortcut presence.
pub fn resolve_windows_app_id_with(
    bundle_id: &str,
    env_aumid: Option<&str>,
    package_family_name: Option<&str>,
    is_debug: bool,
    has_start_menu_shortcut: bool,
) -> Option<String> {
    if let Some(explicit) = env_aumid.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(explicit.to_string());
    }
    if let Some(pfn) = package_family_name.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("{pfn}!{MSIX_APPLICATION_ID}"));
    }
    if is_debug || !has_start_menu_shortcut {
        return None;
    }
    resolve_windows_app_id(bundle_id, None, false)
}

#[cfg(target_os = "windows")]
fn has_windows_start_menu_shortcut() -> bool {
    let roots = [std::env::var_os("APPDATA"), std::env::var_os("ProgramData")];
    for root in roots.into_iter().flatten() {
        let programs = std::path::PathBuf::from(root)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs");
        if programs.join("Ferryx").join("Ferryx.lnk").is_file()
            || programs.join("Ferryx.lnk").is_file()
        {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
fn has_windows_start_menu_shortcut() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn current_windows_package_family_name() -> Option<String> {
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const ERROR_SUCCESS: i32 = 0;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentPackageFamilyName(
            package_family_name_length: *mut u32,
            package_family_name: *mut u16,
        ) -> i32;
    }
    let mut len: u32 = 0;
    // SAFETY: Null buffer with length 0 queries the required UTF-16 buffer length.
    let rc = unsafe { GetCurrentPackageFamilyName(&mut len, std::ptr::null_mut()) };
    if rc != ERROR_INSUFFICIENT_BUFFER || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` is allocated with `len` UTF-16 code units as returned above.
    let rc = unsafe { GetCurrentPackageFamilyName(&mut len, buf.as_mut_ptr()) };
    if rc != ERROR_SUCCESS || len == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

#[cfg(not(target_os = "windows"))]
fn current_windows_package_family_name() -> Option<String> {
    None
}

#[cfg(any(target_os = "windows", test))]
fn should_use_msix_default_notifier(
    env_aumid: Option<&str>,
    package_family_name: Option<&str>,
) -> bool {
    let has_env_aumid = env_aumid.map(str::trim).is_some_and(|s| !s.is_empty());
    let has_pfn = package_family_name
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    !has_env_aumid && has_pfn
}

/// Detects the effective Windows AppUserModelID for the running process.
pub fn detect_windows_app_id(bundle_id: &str) -> Option<String> {
    let env_aumid = std::env::var("FERRYX_AUMID").ok();
    let pfn = current_windows_package_family_name();
    resolve_windows_app_id_with(
        bundle_id,
        env_aumid.as_deref(),
        pfn.as_deref(),
        cfg!(debug_assertions),
        has_windows_start_menu_shortcut(),
    )
}

/// Show a Windows/Linux notification and, when it carries a routing target,
/// register a cancellable click waiter and route clicks through [`NotificationActivations`].
pub(super) fn submit_notification(
    content: &NotificationContent,
    app_id: &str,
    activations: Arc<NotificationActivations>,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let _ = app_id;
        let mut builder = Notification::new();
        builder
            .summary(&content.title)
            .body(&content.body)
            .appname("Ferryx")
            .icon("ferryx")
            .hint(notify_rust::Hint::DesktopEntry("Ferryx".into()));

        let policy = sound_policy(content.sound, NotificationPlatform::current());
        if policy.suppress {
            builder.hint(notify_rust::Hint::SuppressSound(true));
        }

        let waiter = waiter_registration(content);
        if waiter
            .as_ref()
            .is_some_and(|(_, payload)| payload.is_some())
        {
            builder.action(DEFAULT_ACTION_ID, "Open");
        }

        let registration = waiter.as_ref().map(|(key, _)| {
            let (token, cancel_rx) = waiter_registry().register(key.clone());
            (key.clone(), token, cancel_rx)
        });

        let handle = match builder.show() {
            Ok(handle) => handle,
            Err(error) => {
                if let Some((key, token, _)) = &registration {
                    waiter_registry().finish_token(key, *token);
                }
                return Err(error.to_string());
            }
        };

        let Some((_, payload)) = waiter else {
            return Ok(());
        };
        let Some((key, token, mut cancel_rx)) = registration else {
            return Ok(());
        };

        if !matches!(
            cancel_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ) {
            handle.close();
            waiter_registry().finish_token(&key, token);
            return Ok(());
        }

        let sender = match linux_waiter_sender() {
            Ok(sender) => sender,
            Err(error) => {
                handle.close();
                waiter_registry().finish_token(&key, token);
                tracing::error!("notification click waiter runtime failed: {error}");
                return Err(error);
            }
        };
        if let Err(send_err) = sender.send(LinuxClickWaiterJob {
            handle,
            key: key.clone(),
            token,
            cancel_rx,
            payload,
            activations,
        }) {
            send_err.0.handle.close();
            waiter_registry().finish_token(&key, token);
            let error = "notification click waiter channel closed".to_string();
            tracing::error!("{error}");
            return Err(error);
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        use windows::core::{IInspectable, HSTRING};
        use windows::Data::Xml::Dom::XmlDocument;
        use windows::Foundation::TypedEventHandler;
        use windows::UI::Notifications::{
            ToastDismissalReason, ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification,
            ToastNotificationManager,
        };

        let _com = init_windows_com();

        let env_aumid = std::env::var("FERRYX_AUMID").ok();
        let pfn = current_windows_package_family_name();
        let resolved_app_id = resolve_windows_app_id_with(
            app_id,
            env_aumid.as_deref(),
            pfn.as_deref(),
            cfg!(debug_assertions),
            has_windows_start_menu_shortcut(),
        );
        let effective_app_id = resolved_app_id
            .as_deref()
            .unwrap_or(POWERSHELL_FALLBACK_APP_ID)
            .to_string();

        let routed =
            waiter_registration(content).and_then(|(key, payload)| payload.map(|p| (key, p)));
        let silent = content.sound == NotificationSound::Silent;
        let xml_str = build_windows_toast_xml(content, routed.is_some(), silent);

        let xml = XmlDocument::new().map_err(|e| e.to_string())?;
        xml.LoadXml(&HSTRING::from(xml_str))
            .map_err(|e| e.to_string())?;
        let toast = ToastNotification::CreateToastNotification(&xml).map_err(|e| e.to_string())?;

        let raw_tag = content
            .stable_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| routed.as_ref().map(|(k, _)| k.1.as_str()))
            .unwrap_or("ferryx-notice");
        let toast_tag = windows_toast_tag(raw_tag);
        if !toast_tag.is_empty() {
            toast
                .SetTag(&HSTRING::from(&toast_tag))
                .map_err(|e| e.to_string())?;
            toast
                .SetGroup(&HSTRING::from(WINDOWS_TOAST_GROUP))
                .map_err(|e| e.to_string())?;
        }

        let resp_rx = if routed.is_some() {
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel::<ActivationAction>();
            let resp_tx = Arc::new(parking_lot::Mutex::new(Some(resp_tx)));
            {
                let tx = Arc::clone(&resp_tx);
                toast
                    .Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
                        move |_sender, _args| {
                            if let Some(sender) = tx.lock().take() {
                                let _ = sender.send(ActivationAction::Default);
                            }
                            Ok(())
                        },
                    ))
                    .map_err(|e| e.to_string())?;
            }
            {
                let tx = Arc::clone(&resp_tx);
                toast
                    .Dismissed(&TypedEventHandler::<
                        ToastNotification,
                        ToastDismissedEventArgs,
                    >::new(move |_sender, args| {
                        let should_finish = args
                            .as_ref()
                            .and_then(|a| a.Reason().ok())
                            .is_none_or(|reason| reason != ToastDismissalReason::TimedOut);
                        if should_finish {
                            if let Some(sender) = tx.lock().take() {
                                let _ = sender.send(ActivationAction::Dismiss);
                            }
                        }
                        Ok(())
                    }))
                    .map_err(|e| e.to_string())?;
            }
            {
                let tx = Arc::clone(&resp_tx);
                toast
                    .Failed(
                        &TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(
                            move |_sender, _args| {
                                if let Some(sender) = tx.lock().take() {
                                    let _ = sender.send(ActivationAction::Dismiss);
                                }
                                Ok(())
                            },
                        ),
                    )
                    .map_err(|e| e.to_string())?;
            }
            Some(resp_rx)
        } else {
            None
        };

        let notifier = if should_use_msix_default_notifier(env_aumid.as_deref(), pfn.as_deref()) {
            ToastNotificationManager::CreateToastNotifier().or_else(|_| {
                ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
                    &effective_app_id,
                ))
            })
        } else {
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(&effective_app_id))
        }
        .map_err(|e| e.to_string())?;

        // Register in WaiterRegistry only after handlers and notifier creation succeed so
        // early `?` error returns cannot leak a stale waiter entry.
        let registration = routed.as_ref().map(|(key, _)| {
            let (token, cancel_rx) = waiter_registry().register(key.clone());
            (key.clone(), token, cancel_rx)
        });

        if let Err(error) = notifier.Show(&toast) {
            if let Some((key, token, _)) = &registration {
                waiter_registry().finish_token(key, *token);
            }
            return Err(error.to_string());
        }

        let (Some((_, payload)), Some((key, token, mut cancel_rx)), Some(resp_rx)) =
            (routed, registration, resp_rx)
        else {
            return Ok(());
        };

        if !matches!(
            cancel_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ) {
            remove_windows_toast_from_history(&toast_tag, Some(&effective_app_id));
            waiter_registry().finish_token(&key, token);
            return Ok(());
        }

        let sender = match windows_waiter_sender() {
            Ok(sender) => sender,
            Err(error) => {
                waiter_registry().finish_token(&key, token);
                tracing::error!("windows notification click waiter runtime failed: {error}");
                return Err(error);
            }
        };
        if sender
            .try_send(WindowsClickWaiterJob {
                toast,
                resp_rx,
                key: key.clone(),
                token,
                cancel_rx,
                payload,
                activations,
            })
            .is_err()
        {
            waiter_registry().finish_token(&key, token);
            tracing::warn!("windows notification click waiter queue full or closed");
        }
        Ok(())
    }
}

/// Withdraw the routed notification banner for `tag`, cancelling any pending click waiter
/// and closing/removing the OS banner.
pub(super) fn withdraw_by_tag(tag: &str, app_id: &str) -> Result<(), String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Ok(());
    }
    waiter_registry().withdraw(&tag_waiter_key(tag));
    #[cfg(target_os = "windows")]
    {
        let resolved_app_id = detect_windows_app_id(app_id);
        remove_windows_toast_from_history(tag, resolved_app_id.as_deref());
    }
    #[cfg(not(target_os = "windows"))]
    let _ = app_id;
    Ok(())
}

/// Legacy target withdrawal helper kept for tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn withdraw_routed_notification(
    target: &NotificationTarget,
    app_id: &str,
) -> Result<(), String> {
    waiter_registry().withdraw(&target.fence_key());
    let tag = notification_identifier_for_target(target);
    withdraw_by_tag(&tag, app_id)
}

#[cfg(any(target_os = "linux", test))]
fn classify_action(response: &NotificationResponse) -> ActivationAction {
    match response {
        NotificationResponse::Default => ActivationAction::Default,
        NotificationResponse::Action(id) if id == DEFAULT_ACTION_ID => ActivationAction::Default,
        _ => ActivationAction::Dismiss,
    }
}

fn route_payload(
    action: ActivationAction,
    payload: &RoutedPayload,
    activations: &NotificationActivations,
) -> bool {
    let json = payload.target_json();
    let key_json = payload.attention_key_json();
    route_activation(activations, action, Some(&json), key_json.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::activation::NotificationActivation;
    use ferryx_notify::{AttentionKey, BannerContent, SystemNoticeKind};
    use notify_rust::CloseReason;

    fn nav_target() -> NavigationTarget {
        NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
            workspace_hint: Some("ws".into()),
        }
    }

    fn routed_nav(attention_key: Option<AttentionKey>) -> RoutedPayload {
        RoutedPayload {
            target: RoutedTarget::Navigation(nav_target()),
            attention_key,
        }
    }

    fn route_response(
        response: &NotificationResponse,
        payload: &RoutedPayload,
        activations: &NotificationActivations,
    ) -> bool {
        route_payload(classify_action(response), payload, activations)
    }

    #[test]
    fn default_response_routes_canonical_navigation_target() {
        let queue = NotificationActivations::new();
        let payload = routed_nav(None);
        assert!(route_response(
            &NotificationResponse::Default,
            &payload,
            &queue
        ));
        assert_eq!(
            queue.drain(),
            vec![NotificationActivation::from(nav_target())]
        );
    }

    #[test]
    fn default_response_preserves_originating_mcp_attention_key() {
        let queue = NotificationActivations::new();
        let mcp_key = AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "mcp-1".into(),
        };
        let payload = routed_nav(Some(mcp_key.clone()));
        assert!(route_response(
            &NotificationResponse::Default,
            &payload,
            &queue
        ));
        assert_eq!(
            queue.drain(),
            vec![NotificationActivation::new(nav_target(), Some(mcp_key))]
        );
    }

    #[test]
    fn waiter_registration_tracks_targetless_tagged_banners_without_action_payload() {
        let mic_key = AttentionKey::System {
            kind: SystemNoticeKind::RemoteMicrophone,
            id: "mic:Air".into(),
        };
        let content = NotificationContent::from_banner(
            &mic_key,
            &BannerContent {
                title: "Microphone in use".into(),
                body: "Air is talking".into(),
                target: None,
                prompt_action: None,
            },
            true,
            true,
        );
        let (key, payload) =
            waiter_registration(&content).expect("targetless tagged banner registers waiter");
        assert_eq!(key, tag_waiter_key(&mic_key.stable_id()));
        assert!(payload.is_none());
    }

    #[test]
    fn default_named_action_routes_the_target() {
        let queue = NotificationActivations::new();
        let payload = routed_nav(None);
        assert!(route_response(
            &NotificationResponse::Action(DEFAULT_ACTION_ID.into()),
            &payload,
            &queue
        ));
        assert_eq!(queue.drain().len(), 1);
    }

    #[test]
    fn close_and_other_actions_do_not_route() {
        let queue = NotificationActivations::new();
        let payload = routed_nav(None);
        assert!(!route_response(
            &NotificationResponse::Closed(CloseReason::Dismissed),
            &payload,
            &queue
        ));
        assert!(!route_response(
            &NotificationResponse::Action("some-other".into()),
            &payload,
            &queue
        ));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn system_sound_names_the_windows_default_only() {
        let windows = sound_policy(NotificationSound::System, NotificationPlatform::Windows);
        assert_eq!(windows.sound_name, Some(DEFAULT_SOUND_NAME));
        assert!(!windows.suppress);

        let linux = sound_policy(NotificationSound::System, NotificationPlatform::Linux);
        assert_eq!(linux.sound_name, None);
        assert!(!linux.suppress);
    }

    #[test]
    fn silent_sound_suppresses_on_linux_only() {
        let linux = sound_policy(NotificationSound::Silent, NotificationPlatform::Linux);
        assert!(linux.suppress);
        assert_eq!(linux.sound_name, None);

        let windows = sound_policy(NotificationSound::Silent, NotificationPlatform::Windows);
        assert_eq!(windows.sound_name, None);
        assert!(!windows.suppress);
    }

    #[test]
    fn windows_app_id_prefers_msix_package_family_name_over_nsis_and_dev() {
        assert_eq!(
            resolve_windows_app_id(
                "com.ferryx.app",
                Some("Indosaram.Ferryx_abc1234567890"),
                false
            ),
            Some("Indosaram.Ferryx_abc1234567890!Ferryx".to_string())
        );
        assert_eq!(
            resolve_windows_app_id(
                "com.ferryx.app",
                Some("Indosaram.Ferryx_abc1234567890"),
                true
            ),
            Some("Indosaram.Ferryx_abc1234567890!Ferryx".to_string())
        );
        assert_eq!(
            resolve_windows_app_id("com.ferryx.app", None, false),
            Some("com.ferryx.app".to_string())
        );
        assert_eq!(resolve_windows_app_id("com.ferryx.app", None, true), None);
        assert_eq!(resolve_windows_app_id("   ", None, false), None);
    }

    #[test]
    fn windows_app_id_with_honors_explicit_aumid_debug_flag_and_start_menu() {
        assert_eq!(
            resolve_windows_app_id_with("com.ferryx.app", Some("Custom.AUMID"), None, true, false),
            Some("Custom.AUMID".to_string())
        );
        assert_eq!(
            resolve_windows_app_id_with("com.ferryx.app", None, Some("Pkg_123"), true, false),
            Some("Pkg_123!Ferryx".to_string())
        );
        // Debug build without explicit AUMID or MSIX PFN stays None even if shortcut exists.
        assert_eq!(
            resolve_windows_app_id_with("com.ferryx.app", None, None, true, true),
            None
        );
        // Release build without Start-Menu shortcut stays None.
        assert_eq!(
            resolve_windows_app_id_with("com.ferryx.app", None, None, false, false),
            None
        );
        // Packaged release build with Start-Menu shortcut resolves bundle_id.
        assert_eq!(
            resolve_windows_app_id_with("com.ferryx.app", None, None, false, true),
            Some("com.ferryx.app".to_string())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_click_waiter_reuses_single_shared_runtime_sender() {
        let first = linux_waiter_sender().expect("shared waiter runtime initializes");
        let second = linux_waiter_sender().expect("shared waiter runtime reuses singleton");
        assert!(std::ptr::eq(first, second));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_click_waiter_reuses_single_shared_runtime_sender() {
        let first = windows_waiter_sender().expect("shared windows waiter runtime initializes");
        let second =
            windows_waiter_sender().expect("shared windows waiter runtime reuses singleton");
        assert!(std::ptr::eq(first, second));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_withdraw_by_tag_handles_unregistered_dev_binary_cleanly() {
        assert_eq!(
            withdraw_by_tag("ferryx.s.5:local.bk-test", "com.ferryx.app"),
            Ok(())
        );
    }

    #[test]
    fn windows_toast_tag_and_xml_escaping_are_safe() {
        let short = "ferryx.s.5:local.bk-1";
        assert_eq!(windows_toast_tag(short), short);

        let long = format!("ferryx.bp.60:{}.tag", "a".repeat(80));
        let hashed = windows_toast_tag(&long);
        assert!(hashed.encode_utf16().count() <= 64);
        assert_eq!(hashed, windows_toast_tag(&long));

        let mut content = NotificationContent::from_banner(
            &ferryx_notify::AttentionKey::System {
                kind: ferryx_notify::SystemNoticeKind::TestProbe,
                id: "t1".into(),
            },
            &ferryx_notify::BannerContent {
                title: "A & B <tag>".into(),
                body: r#"Quote "here" & 'there'"#.into(),
                target: None,
                prompt_action: None,
            },
            true,
            false,
        );
        content.sound = NotificationSound::Silent;
        let xml = build_windows_toast_xml(&content, true, true);
        assert!(xml.contains("A &amp; B &lt;tag&gt;"));
        assert!(xml.contains(r#"&quot;here&quot; &amp; &apos;there&apos;"#));
        assert!(xml.contains(r#"<audio silent="true"/>"#));
    }

    #[test]
    fn msix_default_notifier_selected_only_when_packaged_without_env_override() {
        assert!(should_use_msix_default_notifier(
            None,
            Some("Indosaram.Ferryx_abc123")
        ));
        assert!(should_use_msix_default_notifier(
            Some("   "),
            Some("Indosaram.Ferryx_abc123")
        ));
        assert!(!should_use_msix_default_notifier(
            Some("Custom.AUMID"),
            Some("Indosaram.Ferryx_abc123")
        ));
        assert!(!should_use_msix_default_notifier(None, None));
        assert!(!should_use_msix_default_notifier(None, Some("   ")));
    }
}
