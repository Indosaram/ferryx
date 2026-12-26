//! The notification permission as the system holds it, read without prompting, and the system
//! screens that change it or limit background work.

use serde::Deserialize;

use crate::mail::commands::{MailCommandError, MailHost};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsScreen {
    Notifications,
    /// Android's battery optimization list; on iPhone the app's page, which has Background App
    /// Refresh.
    Battery,
}

/// Whether notifications can be shown now. Blocking; off the main thread.
#[cfg(target_os = "ios")]
pub(super) fn notifications_allowed() -> Result<bool, String> {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_user_notifications::UNUserNotificationCenter;

    let (sender, receiver) = std::sync::mpsc::channel::<isize>();
    let handler = RcBlock::new(move |settings: *mut AnyObject| {
        // SAFETY: the callback passes a live UNNotificationSettings, whose
        // `authorizationStatus` is an NSInteger enum.
        let status: isize = unsafe { msg_send![settings, authorizationStatus] };
        let _ = sender.send(status);
    });
    let center = UNUserNotificationCenter::currentNotificationCenter();
    // SAFETY: the selector takes a block of one settings object, retained for the call.
    let _: () = unsafe {
        msg_send![&*center, getNotificationSettingsWithCompletionHandler: &*handler]
    };
    let status = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "the notification center did not answer".to_string())?;
    // Authorized, provisional and ephemeral; not determined and denied show nothing.
    Ok(status >= 2)
}

#[cfg(target_os = "android")]
pub(super) fn notifications_allowed() -> Result<bool, String> {
    use jni::objects::JValue;

    crate::push::android::with_app_class(
        "android.app.NotificationManager",
        |env, _, context| {
            let name = env.new_string("notification")?;
            let manager = env
                .call_method(
                    context,
                    "getSystemService",
                    "(Ljava/lang/String;)Ljava/lang/Object;",
                    &[JValue::Object(&name)],
                )?
                .l()?;
            env.call_method(&manager, "areNotificationsEnabled", "()Z", &[])?
                .z()
        },
    )?
    .ok_or_else(|| "the notification manager is missing".to_string())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub(super) fn notifications_allowed() -> Result<bool, String> {
    Err("this platform has no mobile notification permission".to_string())
}

#[cfg(target_os = "ios")]
fn open(app: &tauri::AppHandle, _: SettingsScreen) -> Result<(), String> {
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::MainThreadMarker;
    use objc2_foundation::NSURL;
    use objc2_ui_kit::{UIApplication, UIApplicationOpenSettingsURLString};

    app.run_on_main_thread(|| {
        let (Some(main), Some(dictionary)) =
            (MainThreadMarker::new(), AnyClass::get(c"NSDictionary"))
        else {
            eprintln!("the settings were not opened");
            return;
        };
        // SAFETY: a constant UIKit exports.
        let Some(url) = NSURL::URLWithString(unsafe { UIApplicationOpenSettingsURLString }) else {
            eprintln!("the settings were not opened");
            return;
        };
        let application = UIApplication::sharedApplication(main);
        // SAFETY: `+[NSDictionary dictionary]` returns an empty dictionary.
        let options: Retained<AnyObject> = unsafe { msg_send![dictionary, dictionary] };
        // SAFETY: `-openURL:options:completionHandler:` on the main thread, without a handler.
        let _: () = unsafe {
            msg_send![
                &*application,
                openURL: &*url,
                options: &*options,
                completionHandler: None::<&block2::DynBlock<dyn Fn(Bool)>>
            ]
        };
    })
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "android")]
fn open(_: &tauri::AppHandle, screen: SettingsScreen) -> Result<(), String> {
    use jni::objects::JValue;

    /// `Intent.FLAG_ACTIVITY_NEW_TASK`: started from the application context.
    const NEW_TASK: i32 = 0x1000_0000;
    let action = match screen {
        SettingsScreen::Notifications => "android.settings.APP_NOTIFICATION_SETTINGS",
        // The list needs no permission, unlike asking to be exempted.
        SettingsScreen::Battery => "android.settings.IGNORE_BATTERY_OPTIMIZATION_SETTINGS",
    };
    crate::push::android::with_app_class("android.content.Intent", |env, class, context| {
        let action = env.new_string(action)?;
        let intent = env.new_object(class, "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
        env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(NEW_TASK)])?;
        if screen == SettingsScreen::Notifications {
            let package = env
                .call_method(context, "getPackageName", "()Ljava/lang/String;", &[])?
                .l()?;
            let extra = env.new_string("android.provider.extra.APP_PACKAGE")?;
            env.call_method(
                &intent,
                "putExtra",
                "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
                &[JValue::Object(&extra), JValue::Object(&package)],
            )?;
        }
        env.call_method(
            context,
            "startActivity",
            "(Landroid/content/Intent;)V",
            &[JValue::Object(&intent)],
        )?
        .v()
    })?
    .ok_or_else(|| "the settings are not available".to_string())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn open(_: &tauri::AppHandle, _: SettingsScreen) -> Result<(), String> {
    Err("this platform has no mobile settings".to_string())
}

#[tauri::command]
pub fn cmd_mail_alert_open_settings(
    app: tauri::AppHandle,
    mail: tauri::State<'_, std::sync::Arc<MailHost>>,
    launch: String,
    screen: SettingsScreen,
) -> Result<(), MailCommandError> {
    mail.authorize(&launch)?;
    open(&app, screen).map_err(|error| MailCommandError::new("MAIL_SETTINGS_UNAVAILABLE", error))
}
