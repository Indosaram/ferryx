//! iOS background hooks for the app delegate: the relay signals its remote-notification handler
//! passes on, and the `BGAppRefreshTask` periodic run.

use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Once};
use std::time::Duration;

use block2::{Block, RcBlock};
use objc2::msg_send;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_foundation::{NSError, NSString};
use serde_json::{Map, Value};

use super::hook::{complete_within, Completion, HookOutcome};
use super::registration::TokenStore;
use super::sync::PhoneSync;
use super::{attached_app, fields_from_apns, router, Trigger, REFRESH_TASK_ID};
use crate::mail::{alerts, keystore};

// The app target links it through `scripts/ios-patches.mjs`.
#[link(name = "BackgroundTasks", kind = "framework")]
extern "C" {}

/// iOS grants both hooks about 30 seconds.
const BUDGET: Duration = Duration::from_secs(25);
/// The earliest next periodic run; iOS decides the actual time.
const REFRESH_AFTER_SECS: f64 = 15.0 * 60.0;

/// `UIBackgroundFetchResult` values.
const NEW_DATA: usize = 0;
const NO_DATA: usize = 1;
const FETCH_FAILED: usize = 2;

/// An Objective-C object or block handed to the thread that completes the hook.
struct Handoff<T>(T);

// SAFETY: only used for the completion handler of a fetch, which is moved back to the main thread,
// and for a `BGTask`, which may be completed from any thread.
unsafe impl<T> Send for Handoff<T> {}

impl<T> Handoff<T> {
    // A method, so a closure captures the whole wrapper and not the field inside it.
    fn get(&self) -> &T {
        &self.0
    }
}

fn start(trigger: Trigger, completion: Arc<Completion>) {
    complete_within(BUDGET, completion, move |deadline| {
        let syncer = match attached_app() {
            Some(app) => PhoneSync::App(app),
            None => match keystore::app_platform() {
                Ok(platform) => PhoneSync::Cold(platform),
                Err(error) => {
                    eprintln!("the push hook could not start: {error}");
                    return HookOutcome::Failed;
                }
            },
        };
        let outcome = router().dispatch(&trigger, &syncer, deadline);
        eprintln!("background mail hook: {outcome:?}");
        outcome
    });
}

/// A relay signal from the fetch handler, which is completed exactly once.
pub fn handle_signal(fields: Map<String, Value>, handler: &Block<dyn Fn(usize)>) {
    let handler = Handoff(handler.copy());
    let completion = Completion::new(move |outcome| {
        let result = match outcome {
            HookOutcome::Synced { inserted } if inserted > 0 => NEW_DATA,
            HookOutcome::Synced { .. } | HookOutcome::LeftToWorkers | HookOutcome::Ignored => {
                NO_DATA
            }
            HookOutcome::TimedOut | HookOutcome::Failed => FETCH_FAILED,
        };
        crate::platform::on_main(move |_| handler.get().call((result,)));
    });
    start(Trigger::Signal(fields), completion);
}

fn scheduler() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"BGTaskScheduler")?;
    // SAFETY: `+[BGTaskScheduler sharedScheduler]` returns the shared object.
    unsafe { msg_send![class, sharedScheduler] }
}

/// Registers the periodic run. iOS requires this before the app finishes launching.
pub fn register_refresh_task() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Some(scheduler) = scheduler() else {
            eprintln!("BackgroundTasks is not linked");
            return;
        };
        let identifier = NSString::from_str(REFRESH_TASK_ID);
        let launch = RcBlock::new(|task: *mut AnyObject| run_refresh(task));
        // SAFETY: the selector takes an identifier, an optional queue and a `BGTask` block.
        let registered: Bool = unsafe {
            msg_send![
                &*scheduler,
                registerForTaskWithIdentifier: &*identifier,
                usingQueue: std::ptr::null_mut::<AnyObject>(),
                launchHandler: &*launch
            ]
        };
        if !registered.as_bool() {
            eprintln!("the mail refresh task was not registered");
        }
    });
}

/// Asks for the next periodic run; a pending request is replaced.
pub fn schedule_refresh() {
    let (Some(scheduler), Some(request_class), Some(date_class)) = (
        scheduler(),
        AnyClass::get(c"BGAppRefreshTaskRequest"),
        AnyClass::get(c"NSDate"),
    ) else {
        return;
    };
    let identifier = NSString::from_str(REFRESH_TASK_ID);
    // SAFETY: the documented initializer, property and submit method of these classes.
    let submitted: Result<(), Retained<NSError>> = unsafe {
        let request: Allocated<AnyObject> = msg_send![request_class, alloc];
        let request: Retained<AnyObject> = msg_send![request, initWithIdentifier: &*identifier];
        let date: Retained<AnyObject> =
            msg_send![date_class, dateWithTimeIntervalSinceNow: REFRESH_AFTER_SECS];
        let _: () = msg_send![&*request, setEarliestBeginDate: &*date];
        msg_send![&*scheduler, submitTaskRequest: &*request, error: _]
    };
    if let Err(error) = submitted {
        eprintln!(
            "the mail refresh task was not scheduled: {}",
            error.localizedDescription()
        );
    }
}

fn run_refresh(task: *mut AnyObject) {
    schedule_refresh();
    // SAFETY: the launch handler receives a live `BGTask`; it is retained until completed.
    let Some(task) = (unsafe { Retained::retain(task) }) else {
        return;
    };
    let finished = Handoff(task.clone());
    let completion = Completion::new(move |outcome| {
        let success = !matches!(outcome, HookOutcome::TimedOut | HookOutcome::Failed);
        // SAFETY: `setTaskCompletedWithSuccess:` on the task, called once.
        let _: () = unsafe {
            msg_send![&**finished.get(), setTaskCompletedWithSuccess: Bool::new(success)]
        };
    });
    let expired = Arc::clone(&completion);
    let expiry = RcBlock::new(move || {
        expired.finish(HookOutcome::TimedOut);
    });
    // SAFETY: `expirationHandler` is a copied `void (^)(void)` property.
    let _: () = unsafe { msg_send![&*task, setExpirationHandler: &*expiry] };
    start(Trigger::Periodic, completion);
}

/// Keeps a token APNs handed out. Blocking.
pub fn store_token(token: &str, sandbox: bool) {
    let saved = keystore::app_platform()
        .map_err(|error| error.to_string())
        .and_then(|platform| {
            let changed = TokenStore::open(platform.as_ref())?.save(token, sandbox)?;
            Ok((changed, platform))
        });
    match saved {
        Ok((true, platform)) => alerts::spawn_run(platform, alerts::Reason::Background),
        Ok((false, _)) => {}
        Err(error) => eprintln!("the APNs token was not stored: {error}"),
    }
}

/// Text a C caller passed; `None` for null or invalid UTF-8.
///
/// # Safety
///
/// `text` is null or a NUL-terminated string that lives until this returns.
unsafe fn text(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: passed on to the caller.
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// Keeps a panic from unwinding into Swift; the panic hook has already reported it.
fn guarded<T>(fallback: T, work: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or(fallback)
}

/// [`register_refresh_task`] for a Swift app delegate. iOS ends an app that calls it after it
/// finished launching.
#[no_mangle]
pub extern "C" fn ferryx_push_register_refresh_task() {
    guarded((), register_refresh_task);
}

/// [`store_token`] for a Swift app delegate, with the token in hexadecimal. Returns at once.
///
/// # Safety
///
/// `token` is null or a NUL-terminated string that lives until this returns.
#[no_mangle]
pub unsafe extern "C" fn ferryx_push_store_token(token: *const c_char, sandbox: bool) {
    guarded((), || {
        // SAFETY: passed on to the caller.
        if let Some(token) = unsafe { text(token) } {
            crate::runtime::spawn_blocking(move || store_token(&token, sandbox));
        }
    });
}

/// [`handle_signal`] for a Swift app delegate, with `userInfo` as JSON. `false`: it is no relay
/// signal, and `completion` is still the caller's to call. Otherwise it is called exactly once,
/// on the main thread, with a `UIBackgroundFetchResult`.
///
/// # Safety
///
/// `user_info` is null or a NUL-terminated string that lives until this returns.
#[no_mangle]
pub unsafe extern "C" fn ferryx_push_handle_signal(
    user_info: *const c_char,
    completion: &Block<dyn Fn(usize)>,
) -> bool {
    guarded(false, || {
        // SAFETY: passed on to the caller.
        let fields = unsafe { text(user_info) }
            .and_then(|json| serde_json::from_str::<Value>(&json).ok())
            .and_then(|info| fields_from_apns(&info));
        let Some(fields) = fields else {
            return false;
        };
        handle_signal(fields, completion);
        true
    })
}
