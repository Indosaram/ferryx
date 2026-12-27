//! `UNUserNotificationCenter` requests of [`super::notices`]. A tap reaches the page through the
//! delegate `apns` installs, which reads `userInfo["url"]`. Every call blocks, off the main thread.

use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_foundation::{NSError, NSString};
use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};

use super::notices::{tap_link, NoticePlatform, ScheduledNotice, OUTBOX_ID};

const ANSWER: Duration = Duration::from_secs(5);
/// The first request shows the system prompt and waits for the user.
const PROMPT: Duration = Duration::from_secs(120);

pub(super) struct Notices;

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass, String> {
    AnyClass::get(name).ok_or_else(|| format!("{name:?} is not available"))
}

fn answer<T>(receiver: Receiver<T>, wait: Duration) -> Result<T, String> {
    receiver
        .recv_timeout(wait)
        .map_err(|_| "the notification center did not answer".to_string())
}

/// The identifiers of the array a `get...WithCompletionHandler:` call hands out; delivered
/// notifications wrap their request.
fn identifiers(delivered: bool) -> Result<Vec<String>, String> {
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let (sender, receiver) = channel::<Vec<String>>();
    let handler = RcBlock::new(move |array: *mut AnyObject| {
        let mut found = Vec::new();
        // SAFETY: the callback passes a live NSArray of UNNotificationRequest or UNNotification.
        unsafe {
            if let Some(array) = array.as_ref() {
                let count: usize = msg_send![array, count];
                for index in 0..count {
                    let mut item: Retained<AnyObject> = msg_send![array, objectAtIndex: index];
                    if delivered {
                        item = msg_send![&*item, request];
                    }
                    let identifier: Retained<NSString> = msg_send![&*item, identifier];
                    found.push(identifier.to_string());
                }
            }
        }
        let _ = sender.send(found);
    });
    // SAFETY: both selectors take one `void (^)(NSArray *)` block.
    unsafe {
        if delivered {
            let _: () =
                msg_send![&*center, getDeliveredNotificationsWithCompletionHandler: &*handler];
        } else {
            let _: () =
                msg_send![&*center, getPendingNotificationRequestsWithCompletionHandler: &*handler];
        }
    }
    answer(receiver, ANSWER)
}

fn string_array(value: &str) -> Result<Retained<AnyObject>, String> {
    let value = NSString::from_str(value);
    // SAFETY: `+[NSArray arrayWithObject:]` with a live string.
    Ok(unsafe { msg_send![class(c"NSArray")?, arrayWithObject: &*value] })
}

/// Submits a request; `after` seconds from now, or at once.
fn add(
    identifier: &str,
    title: &str,
    body: &str,
    link: Option<&str>,
    after: Option<f64>,
    slot: Option<(&str, bool)>,
) -> Result<(), String> {
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let identifier = NSString::from_str(identifier);
    let (sender, receiver) = channel::<Result<(), String>>();
    let handler = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: a non-null error is the object the callback passed.
        let result = match unsafe { error.as_ref() } {
            Some(error) => Err(error.localizedDescription().to_string()),
            None => Ok(()),
        };
        let _ = sender.send(result);
    });
    // SAFETY: the documented initializers and setters of these UserNotifications classes.
    unsafe {
        let content: Retained<AnyObject> = msg_send![class(c"UNMutableNotificationContent")?, new];
        let _: () = msg_send![&*content, setTitle: &*NSString::from_str(title)];
        let _: () = msg_send![&*content, setBody: &*NSString::from_str(body)];
        if let Some(link) = link {
            let link = NSString::from_str(link);
            let key = NSString::from_str("url");
            let info: Retained<AnyObject> = msg_send![
                class(c"NSDictionary")?,
                dictionaryWithObject: &*link,
                forKey: &*key
            ];
            let _: () = msg_send![&*content, setUserInfo: &*info];
        }
        if let Some((subtitle, sound)) = slot {
            let _: () = msg_send![&*content, setSubtitle: &*NSString::from_str(subtitle)];
            if sound {
                let default: Retained<AnyObject> =
                    msg_send![class(c"UNNotificationSound")?, defaultSound];
                let _: () = msg_send![&*content, setSound: &*default];
            }
        }
        let trigger: Option<Retained<AnyObject>> = match after {
            Some(seconds) => Some(msg_send![
                class(c"UNTimeIntervalNotificationTrigger")?,
                triggerWithTimeInterval: seconds,
                repeats: Bool::NO
            ]),
            None => None,
        };
        let request: Retained<AnyObject> = msg_send![
            class(c"UNNotificationRequest")?,
            requestWithIdentifier: &*identifier,
            content: &*content,
            trigger: trigger.as_deref()
        ];
        let _: () = msg_send![&*center, addNotificationRequest: &*request, withCompletionHandler: &*handler];
    }
    answer(receiver, ANSWER)?
}

impl NoticePlatform for Notices {
    fn permission(&self) -> Result<bool, String> {
        let (sender, receiver) = channel::<bool>();
        let handler = RcBlock::new(move |granted: Bool, _: *mut NSError| {
            let _ = sender.send(granted.as_bool());
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &handler,
            );
        answer(receiver, PROMPT)
    }

    fn known(&self) -> Result<Vec<String>, String> {
        let mut known = identifiers(false)?;
        known.extend(identifiers(true)?);
        known.sort();
        known.dedup();
        Ok(known)
    }

    fn arm(&self, identifier: &str, notice: &ScheduledNotice) -> Result<(), String> {
        let shown = string_array(identifier)?;
        let center = UNUserNotificationCenter::currentNotificationCenter();
        // SAFETY: the selector takes an array of identifier strings.
        let _: () =
            unsafe { msg_send![&*center, removeDeliveredNotificationsWithIdentifiers: &*shown] };
        let after = (notice.due_at_ms - chrono::Utc::now().timestamp_millis()) as f64 / 1000.0;
        add(
            identifier,
            &notice.title,
            &notice.body,
            Some(&tap_link(&notice.id)),
            // A time-interval trigger must be in the future.
            Some(after.max(1.0)),
            None,
        )
    }

    fn remove(&self, identifier: &str) -> Result<(), String> {
        let identifiers = string_array(identifier)?;
        let center = UNUserNotificationCenter::currentNotificationCenter();
        // SAFETY: both selectors take an array of identifier strings.
        unsafe {
            let _: () = msg_send![&*center, removePendingNotificationRequestsWithIdentifiers: &*identifiers];
            let _: () =
                msg_send![&*center, removeDeliveredNotificationsWithIdentifiers: &*identifiers];
        }
        Ok(())
    }
}

impl Notices {
    /// A new message, shown at once under its ledger key.
    pub(super) fn show_new(&self, identifier: &str, title: &str, body: &str) -> Result<(), String> {
        add(identifier, title, body, None, None, None)
    }

    /// The one notification of a fast-alert account; it replaces what is listed under `slot`.
    pub(super) fn show_slot(
        &self,
        slot: &str,
        title: &str,
        subtitle: &str,
        body: &str,
        sound: bool,
    ) -> Result<(), String> {
        add(slot, title, body, None, None, Some((subtitle, sound)))
    }

    pub(super) fn delivered(&self, identifier: &str) -> Result<bool, String> {
        Ok(identifiers(true)?.iter().any(|found| found == identifier))
    }

    /// The open-Ferryx notice, with the text of the app's `Localizable.strings`.
    pub(super) fn show_attention(&self) -> Result<(), String> {
        let key = NSString::from_str("mail_attention_body");
        // SAFETY: `+[NSString localizedUserNotificationStringForKey:arguments:]` with no
        // arguments.
        let body: Retained<NSString> = unsafe {
            msg_send![
                class(c"NSString")?,
                localizedUserNotificationStringForKey: &*key,
                arguments: None::<&AnyObject>
            ]
        };
        add(
            "ferryx-mail-attention",
            "Ferryx",
            &body.to_string(),
            None,
            None,
            None,
        )
    }

    pub(super) fn show_outbox(&self, title: &str, body: &str) -> Result<(), String> {
        add(OUTBOX_ID, title, body, None, None, None)
    }
}
