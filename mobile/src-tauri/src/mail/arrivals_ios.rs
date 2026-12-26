//! [`super::arrivals`] on iOS. The announced keys are the App Group list the notification
//! extension reads and writes (`ios-templates/extensions/shared/MailAlert.swift`).

use std::sync::{Mutex, PoisonError};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{NSArray, NSString};

use super::arrivals::{announced, ArrivalSink, SlotAlert, SlotSink};
use super::notices_ios::Notices;

const SUITE: &str = "group.com.ferryx.mobile";
const LEDGER_KEY: &str = "ferryx.mail.notified";
/// `MailAlert.rulesKey` in the notification extension.
const RULES_KEY: &str = "ferryx.mail.rules";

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

/// `MailAlert.watchedKey` in the notification extension.
fn watched_key(handle: &str) -> String {
    format!("ferryx.mail.watched.{handle}")
}

fn count_key(slot: &str) -> String {
    format!("ferryx.mail.slot.{slot}")
}

fn number(key: &str) -> Result<f64, String> {
    let defaults = group_defaults()?;
    let key = NSString::from_str(key);
    // SAFETY: `-doubleForKey:` answers 0 for a missing key.
    Ok(unsafe { msg_send![&*defaults, doubleForKey: &*key] })
}

fn stored_keys(defaults: &AnyObject) -> Vec<String> {
    let key = NSString::from_str(LEDGER_KEY);
    // SAFETY: `-stringArrayForKey:` returns an array of strings or nil.
    let stored: Option<Retained<NSArray<NSString>>> =
        unsafe { msg_send![defaults, stringArrayForKey: &*key] };
    stored
        .map(|array| {
            (0..array.count())
                .map(|index| array.objectAtIndex(index).to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn store_keys(defaults: &AnyObject, keys: &[String]) {
    let keys: Vec<Retained<NSString>> = keys.iter().map(|key| NSString::from_str(key)).collect();
    let keys = NSArray::from_retained_slice(&keys);
    let key = NSString::from_str(LEDGER_KEY);
    // SAFETY: a property-list array stored under a string key.
    let _: () = unsafe { msg_send![defaults, setObject: &*keys, forKey: &*key] };
}

/// The body of a message without a subject, from the app's `Localizable.strings`.
fn no_subject() -> Result<String, String> {
    localized("mail_no_subject")
}

fn localized(name: &str) -> Result<String, String> {
    let key = NSString::from_str(name);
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

pub(super) fn publish_rules(json: &str) -> Result<(), String> {
    let defaults = group_defaults()?;
    let (key, value) = (NSString::from_str(RULES_KEY), NSString::from_str(json));
    // SAFETY: a property-list string stored under a string key.
    let _: () = unsafe { msg_send![&*defaults, setObject: &*value, forKey: &*key] };
    Ok(())
}

impl ArrivalSink for Sink {
    fn post_once(&self, key: &str, title: &str, body: &str) -> Result<(), String> {
        let _guard = LEDGER.lock().unwrap_or_else(PoisonError::into_inner);
        let defaults = group_defaults()?;
        let Some(next) = announced(stored_keys(&defaults), key) else {
            return Ok(());
        };
        let body = if body.is_empty() {
            no_subject()?
        } else {
            body.to_string()
        };
        Notices.show_new(key, title, &body)?;
        store_keys(&defaults, &next);
        Ok(())
    }
}

impl SlotSink for Sink {
    fn announced(&self) -> Result<Vec<String>, String> {
        Ok(stored_keys(&*group_defaults()?))
    }

    fn watched_at(&self, handle: &str) -> Result<Option<i64>, String> {
        let at = number(&watched_key(handle))?;
        Ok((at > 0.0).then_some(at as i64))
    }

    fn clear_watched(&self, handle: &str) -> Result<(), String> {
        let defaults = group_defaults()?;
        let key = NSString::from_str(&watched_key(handle));
        // SAFETY: removes a string key.
        let _: () = unsafe { msg_send![&*defaults, removeObjectForKey: &*key] };
        Ok(())
    }

    fn listed_count(&self, slot: &str) -> Result<usize, String> {
        if !Notices.delivered(slot)? {
            return Ok(0);
        }
        Ok(number(&count_key(slot))? as usize)
    }

    fn post_slot(&self, slot: &str, alert: &SlotAlert) -> Result<(), String> {
        let subtitle = localized("mail_slot_count")?.replace("%d", &alert.count.to_string());
        let body = if alert.body.is_empty() {
            no_subject()?
        } else {
            alert.body.clone()
        };
        Notices.show_slot(slot, &alert.title, &subtitle, &body, !alert.silent)?;
        let defaults = group_defaults()?;
        let key = NSString::from_str(&count_key(slot));
        let count = alert.count as f64;
        // SAFETY: a number stored under a string key.
        let _: () = unsafe { msg_send![&*defaults, setDouble: count, forKey: &*key] };
        Ok(())
    }

    fn record(&self, keys: &[String]) -> Result<(), String> {
        let _guard = LEDGER.lock().unwrap_or_else(PoisonError::into_inner);
        let defaults = group_defaults()?;
        let mut ledger = stored_keys(&defaults);
        for key in keys {
            if let Some(next) = announced(ledger.clone(), key) {
                ledger = next;
            }
        }
        store_keys(&defaults, &ledger);
        Ok(())
    }
}
