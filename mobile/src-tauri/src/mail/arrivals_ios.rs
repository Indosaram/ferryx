//! [`super::arrivals`] on iOS. The announced keys are the App Group list the notification
//! extension reads and writes (`ios-templates/extensions/shared/MailAlert.swift`).

use std::sync::{Mutex, PoisonError};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{NSArray, NSString};

use super::arrivals::{announced, ArrivalSink};
use super::notices_ios::Notices;

const SUITE: &str = "group.com.ferryx.mobile";
const LEDGER_KEY: &str = "ferryx.mail.notified";

static LEDGER: Mutex<()> = Mutex::new(());

pub(super) struct Sink;

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass, String> {
    AnyClass::get(name).ok_or_else(|| format!("{name:?} is not available"))
}

fn group_defaults() -> Result<Retained<AnyObject>, String> {
    let class = class(c"NSUserDefaults")?;
    let suite = NSString::from_str(SUITE);
    // SAFETY: `-initWithSuiteName:` on a fresh allocation, returning a retained object or nil.
    let defaults: Option<Retained<AnyObject>> = unsafe {
        let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class, alloc];
        msg_send![allocated, initWithSuiteName: &*suite]
    };
    defaults.ok_or_else(|| "the app group is not available".to_string())
}

/// The body of a message without a subject, from the app's `Localizable.strings`.
fn no_subject() -> Result<String, String> {
    let key = NSString::from_str("mail_no_subject");
    // SAFETY: `+[NSString localizedUserNotificationStringForKey:arguments:]` with no arguments.
    let text: Retained<NSString> = unsafe {
        msg_send![
            class(c"NSString")?,
            localizedUserNotificationStringForKey: &*key,
            arguments: None::<&AnyObject>
        ]
    };
    Ok(text.to_string())
}

impl ArrivalSink for Sink {
    fn post_once(&self, key: &str, title: &str, body: &str) -> Result<(), String> {
        let _guard = LEDGER.lock().unwrap_or_else(PoisonError::into_inner);
        let defaults = group_defaults()?;
        let ledger_key = NSString::from_str(LEDGER_KEY);
        // SAFETY: `-stringArrayForKey:` returns an array of strings or nil.
        let stored: Option<Retained<NSArray<NSString>>> =
            unsafe { msg_send![&*defaults, stringArrayForKey: &*ledger_key] };
        let ledger: Vec<String> = stored
            .map(|array| {
                (0..array.count())
                    .map(|index| array.objectAtIndex(index).to_string())
                    .collect()
            })
            .unwrap_or_default();
        let Some(next) = announced(ledger, key) else {
            return Ok(());
        };
        let body = if body.is_empty() {
            no_subject()?
        } else {
            body.to_string()
        };
        Notices.show_new(key, title, &body)?;
        let next: Vec<Retained<NSString>> = next.iter().map(|key| NSString::from_str(key)).collect();
        let next = NSArray::from_retained_slice(&next);
        // SAFETY: a property-list array stored under a string key.
        let _: () = unsafe { msg_send![&*defaults, setObject: &*next, forKey: &*ledger_key] };
        Ok(())
    }
}
