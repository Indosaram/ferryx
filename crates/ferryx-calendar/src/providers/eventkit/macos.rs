//! EventKit on macOS, over the Objective-C runtime.
//!
//! Every call runs on a blocking thread with its own `EKEventStore`. Access is asked with
//! `requestFullAccessToEventsWithCompletion:` (macOS 14 and later) or
//! `requestAccessToEntityType:completion:` before it; a refusal tells the owner where to allow
//! it. The calling binary needs `NSCalendarsFullAccessUsageDescription` (and, before macOS 14,
//! `NSCalendarsUsageDescription`) in its Info.plist for the system to show the prompt.
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use chrono::{DateTime, TimeZone, Utc};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{msg_send, sel};
use objc2_foundation::NSString;

use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};

#[link(name = "EventKit", kind = "framework")]
extern "C" {}

/// `EKEntityTypeEvent`.
const ENTITY_EVENT: usize = 0;
/// `EKSpanThisEvent`.
const SPAN_THIS_EVENT: isize = 0;
/// `EKEventAvailabilityFree`.
const AVAILABILITY_FREE: isize = 1;
/// `EKAuthorizationStatus`: not determined, restricted, denied, full access, write only.
const STATUS_NOT_DETERMINED: isize = 0;
const STATUS_FULL_ACCESS: isize = 3;
const DENIED: &str = "Ferryx Daemon may not read your calendars: allow Ferryx Daemon in System Settings > Privacy & Security > Calendars (full access), then try again";

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass> {
    AnyClass::get(name)
        .ok_or_else(|| CalendarError::Unavailable("EventKit is not available on this Mac".into()))
}

fn store() -> Result<Retained<AnyObject>> {
    let cls = class(c"EKEventStore")?;
    let store: Option<Retained<AnyObject>> = unsafe { msg_send![cls, new] };
    store.ok_or_else(|| CalendarError::Unavailable("EventKit returned no event store".into()))
}

fn status() -> Result<isize> {
    let cls = class(c"EKEventStore")?;
    Ok(unsafe { msg_send![cls, authorizationStatusForEntityType: ENTITY_EVENT] })
}

fn ask(store: &AnyObject) -> Result<bool> {
    let (tx, rx) = mpsc::channel::<bool>();
    let block: RcBlock<dyn Fn(Bool, *mut AnyObject)> =
        RcBlock::new(move |granted: Bool, _error: *mut AnyObject| {
            let _ = tx.send(granted.as_bool());
        });
    let modern: Bool = unsafe {
        msg_send![store, respondsToSelector: sel!(requestFullAccessToEventsWithCompletion:)]
    };
    if modern.as_bool() {
        let _: () = unsafe { msg_send![store, requestFullAccessToEventsWithCompletion: &*block] };
    } else {
        let _: () = unsafe {
            msg_send![store, requestAccessToEntityType: ENTITY_EVENT, completion: &*block]
        };
    }
    rx.recv_timeout(Duration::from_secs(300))
        .map_err(|_| CalendarError::Auth("the calendar access prompt was not answered".into()))
}

/// Full access, asked for when it was never decided.
fn ensure_access(store: &AnyObject) -> Result<()> {
    match status()? {
        STATUS_FULL_ACCESS => Ok(()),
        STATUS_NOT_DETERMINED => {
            if ask(store)? {
                Ok(())
            } else {
                Err(CalendarError::Auth(DENIED.into()))
            }
        }
        _ => Err(CalendarError::Auth(DENIED.into())),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CalendarError::Io(format!("the EventKit worker failed: {error}")))?
}

fn string(object: Option<Retained<NSString>>) -> Option<String> {
    object.map(|text| text.to_string())
}

fn date(at: DateTime<Utc>) -> Result<Retained<AnyObject>> {
    let cls = class(c"NSDate")?;
    let seconds = at.timestamp() as f64 + f64::from(at.timestamp_subsec_millis()) / 1000.0;
    let date: Option<Retained<AnyObject>> =
        unsafe { msg_send![cls, dateWithTimeIntervalSince1970: seconds] };
    date.ok_or_else(|| CalendarError::Io("NSDate returned nothing".into()))
}

fn from_date(object: Option<Retained<AnyObject>>) -> Option<DateTime<Utc>> {
    let object = object?;
    let seconds: f64 = unsafe { msg_send![&*object, timeIntervalSince1970] };
    Utc.timestamp_millis_opt((seconds * 1000.0).round() as i64)
        .single()
}

fn event_of(connection_id: &str, event: &AnyObject) -> Option<CalendarEvent> {
    unsafe {
        let id = string(msg_send![event, eventIdentifier])?;
        let start = from_date(msg_send![event, startDate])?;
        let end = from_date(msg_send![event, endDate]).unwrap_or(start);
        let all_day: Bool = msg_send![event, isAllDay];
        let availability: isize = msg_send![event, availability];
        let calendar: Option<Retained<AnyObject>> = msg_send![event, calendar];
        let calendar_id = calendar
            .and_then(|calendar| string(msg_send![&*calendar, calendarIdentifier]))
            .unwrap_or_default();
        Some(CalendarEvent {
            provider: ProviderKind::Eventkit,
            connection_id: connection_id.to_owned(),
            calendar_id,
            event_id: id,
            title: string(msg_send![event, title]).unwrap_or_default(),
            start,
            end,
            all_day: all_day.as_bool(),
            location: string(msg_send![event, location]).filter(|location| !location.is_empty()),
            busy: availability != AVAILABILITY_FREE,
        })
    }
}

fn selected_calendars(store: &AnyObject, ids: &[String]) -> Result<Option<Retained<AnyObject>>> {
    if ids.is_empty() {
        return Ok(None);
    }
    let all: Option<Retained<AnyObject>> =
        unsafe { msg_send![store, calendarsForEntityType: ENTITY_EVENT] };
    let Some(all) = all else {
        return Ok(None);
    };
    let count: usize = unsafe { msg_send![&*all, count] };
    let array_class = class(c"NSMutableArray")?;
    let chosen: Option<Retained<AnyObject>> = unsafe { msg_send![array_class, array] };
    let chosen =
        chosen.ok_or_else(|| CalendarError::Io("NSMutableArray returned nothing".into()))?;
    for index in 0..count {
        let calendar: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*all, objectAtIndex: index] };
        let Some(calendar) = calendar else { continue };
        let id = string(unsafe { msg_send![&*calendar, calendarIdentifier] }).unwrap_or_default();
        if ids.iter().any(|wanted| *wanted == id) {
            let _: () = unsafe { msg_send![&*chosen, addObject: &*calendar] };
        }
    }
    Ok(Some(chosen))
}

pub(super) async fn request_access() -> Result<()> {
    blocking(|| {
        let store = store()?;
        ensure_access(&store)
    })
    .await
}

pub(super) async fn list_events(
    connection_id: &str,
    calendars: &[String],
    window: &TimeWindow,
) -> Result<Vec<CalendarEvent>> {
    let (connection_id, calendars, window) =
        (connection_id.to_owned(), calendars.to_vec(), *window);
    blocking(move || {
        let store = store()?;
        ensure_access(&store)?;
        let start = date(window.start)?;
        let end = date(window.end)?;
        let chosen = selected_calendars(&store, &calendars)?;
        let chosen_ref: Option<&AnyObject> = chosen.as_deref();
        let predicate: Option<Retained<AnyObject>> = unsafe {
            msg_send![&*store, predicateForEventsWithStartDate: &*start, endDate: &*end, calendars: chosen_ref]
        };
        let predicate = predicate.ok_or_else(|| CalendarError::Io("EventKit built no predicate".into()))?;
        let events: Option<Retained<AnyObject>> = unsafe { msg_send![&*store, eventsMatchingPredicate: &*predicate] };
        let mut out = Vec::new();
        if let Some(events) = events {
            let count: usize = unsafe { msg_send![&*events, count] };
            for index in 0..count {
                let event: Option<Retained<AnyObject>> = unsafe { msg_send![&*events, objectAtIndex: index] };
                if let Some(event) = event.as_deref().and_then(|event| event_of(&connection_id, event)) {
                    out.push(event);
                }
            }
        }
        out.sort_by_key(|event| event.start);
        Ok(out)
    })
    .await
}

pub(super) async fn save_event(
    connection_id: &str,
    event_id: Option<&str>,
    draft: &EventDraft,
) -> Result<CalendarEvent> {
    let (connection_id, event_id, draft) = (
        connection_id.to_owned(),
        event_id.map(str::to_owned),
        draft.clone(),
    );
    blocking(move || {
        let store = store()?;
        ensure_access(&store)?;
        let event: Option<Retained<AnyObject>> = match &event_id {
            Some(id) => unsafe {
                msg_send![&*store, eventWithIdentifier: &*NSString::from_str(id)]
            },
            None => {
                let cls = class(c"EKEvent")?;
                unsafe { msg_send![cls, eventWithEventStore: &*store] }
            }
        };
        let event = event.ok_or_else(|| CalendarError::Invalid("no such Calendar event".into()))?;
        let calendar: Option<Retained<AnyObject>> = match &draft.calendar_id {
            Some(id) => unsafe {
                msg_send![&*store, calendarWithIdentifier: &*NSString::from_str(id)]
            },
            None if event_id.is_none() => unsafe {
                msg_send![&*store, defaultCalendarForNewEvents]
            },
            None => None,
        };
        let start = date(draft.start)?;
        let end = date(draft.end)?;
        unsafe {
            let _: () = msg_send![&*event, setTitle: &*NSString::from_str(draft.title.trim())];
            let _: () = msg_send![&*event, setStartDate: &*start];
            let _: () = msg_send![&*event, setEndDate: &*end];
            let _: () = msg_send![&*event, setAllDay: Bool::new(draft.all_day)];
            if let Some(location) = &draft.location {
                let _: () = msg_send![&*event, setLocation: &*NSString::from_str(location)];
            }
            if let Some(notes) = &draft.description {
                let _: () = msg_send![&*event, setNotes: &*NSString::from_str(notes)];
            }
            if let Some(calendar) = &calendar {
                let _: () = msg_send![&*event, setCalendar: &**calendar];
            }
        }
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let saved: Bool = unsafe {
            msg_send![&*store, saveEvent: &*event, span: SPAN_THIS_EVENT, error: &mut error]
        };
        if !saved.as_bool() {
            return Err(CalendarError::Io(format!(
                "Calendar refused the event{}",
                describe(error)
            )));
        }
        event_of(&connection_id, &event)
            .ok_or_else(|| CalendarError::Io("the saved event has no identifier".into()))
    })
    .await
}

pub(super) async fn delete_event(event_id: &str) -> Result<()> {
    let event_id = event_id.to_owned();
    blocking(move || {
        let store = store()?;
        ensure_access(&store)?;
        let event: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*store, eventWithIdentifier: &*NSString::from_str(&event_id)] };
        let event = event.ok_or_else(|| CalendarError::Invalid("no such Calendar event".into()))?;
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let removed: Bool = unsafe {
            msg_send![&*store, removeEvent: &*event, span: SPAN_THIS_EVENT, error: &mut error]
        };
        if removed.as_bool() {
            Ok(())
        } else {
            Err(CalendarError::Io(format!(
                "Calendar refused the removal{}",
                describe(error)
            )))
        }
    })
    .await
}

/// `: <localizedDescription>` of an `NSError`, or nothing.
fn describe(error: *mut AnyObject) -> String {
    if error.is_null() {
        return String::new();
    }
    let text: Option<Retained<NSString>> = unsafe { msg_send![&*error, localizedDescription] };
    string(text)
        .map(|text| format!(": {text}"))
        .unwrap_or_default()
}
