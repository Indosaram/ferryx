//! C ABI exports for iOS CarPlay (`#[cfg(target_os = "ios")]`).
//!
//! All returned `*mut c_char` JSON strings are heap-allocated C strings that the Swift caller
//! must free with [`ferryx_car_free_string`]. No Rust panic may unwind across these boundaries.

use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::runtime::block_on;

use super::client::{CarAnswerDecisionRequest, CarClient, CarTurnRequest};
use super::credentials::CarStore;
use super::live_session::{self, CarLiveStartRequest};
use super::{
    wire_answer_decision_json, wire_decisions_json, wire_error_json, wire_live_start_json,
    wire_status_json, wire_turn_json, CarBridgeStatus, CarError, CarErrorCode,
};

#[derive(Clone, Copy)]
struct SendCtx(*mut c_void);

// SAFETY: The iOS Swift caller guarantees `ctx` outlives the active Live Voice session
// (or maps it via an opaque handle table).
unsafe impl Send for SendCtx {}
unsafe impl Sync for SendCtx {}

impl SendCtx {
    /// Read through a method so a closure captures the wrapper, not its bare pointer.
    fn get(self) -> *mut c_void {
        self.0
    }
}

fn into_c_string(mut text: String) -> *mut c_char {
    if text.as_bytes().contains(&0) {
        text = text.replace('\0', "");
    }
    CString::new(text)
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"errorCode":"BAD_REPLY"}"#).unwrap())
        .into_raw()
}

fn c_str_to_string(ptr: *const c_char) -> Result<String, CarError> {
    if ptr.is_null() {
        return Err(CarError::invalid_request("null C string argument"));
    }
    // SAFETY: Non-null NUL-terminated UTF-8 string supplied by Swift FFI caller.
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| CarError::invalid_request("invalid UTF-8 argument"))?;
    Ok(s.to_owned())
}

fn panic_error_c_string() -> *mut c_char {
    let err = CarError::new(CarErrorCode::BadReply, "internal panic in Car Bridge");
    into_c_string(
        serde_json::to_string(&wire_error_json(&err))
            .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned()),
    )
}

#[no_mangle]
pub extern "C" fn ferryx_car_status() -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let client = CarClient::new(CarStore::Ios);
        let status: CarBridgeStatus = block_on(client.status());
        into_c_string(wire_status_json(&status, false))
    }))
    .unwrap_or_else(|_| {
        into_c_string(
            r#"{"signedIn":false,"liveAvailable":false,"pendingDecisionCount":0,"errorCode":"BAD_REPLY","errorMessage":"internal panic"}"#.to_owned(),
        )
    })
}

#[no_mangle]
pub extern "C" fn ferryx_car_send_turn(req_json: *const c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let result = (|| {
            let raw = c_str_to_string(req_json)?;
            let req: CarTurnRequest = serde_json::from_str(&raw).map_err(|e| {
                CarError::invalid_request(format!("invalid turn request JSON: {e}"))
            })?;
            let client = CarClient::new(CarStore::Ios);
            block_on(client.send_turn(req))
        })();
        into_c_string(wire_turn_json(result))
    }))
    .unwrap_or_else(|_| panic_error_c_string())
}

#[no_mangle]
pub extern "C" fn ferryx_car_list_decisions() -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let client = CarClient::new(CarStore::Ios);
        let result = block_on(client.list_decisions());
        into_c_string(wire_decisions_json(result))
    }))
    .unwrap_or_else(|_| panic_error_c_string())
}

#[no_mangle]
pub extern "C" fn ferryx_car_answer_decision(req_json: *const c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let result = (|| {
            let raw = c_str_to_string(req_json)?;
            let req: CarAnswerDecisionRequest = serde_json::from_str(&raw).map_err(|e| {
                CarError::invalid_request(format!("invalid answer decision JSON: {e}"))
            })?;
            let client = CarClient::new(CarStore::Ios);
            block_on(client.answer_decision(
                &req.session_ref,
                &req.prompt_id,
                req.screen_revision.as_deref(),
                req.option_index,
            ))
        })();
        into_c_string(wire_answer_decision_json(result))
    }))
    .unwrap_or_else(|_| panic_error_c_string())
}

#[no_mangle]
pub extern "C" fn ferryx_car_live_start(
    req_json: *const c_char,
    on_event: extern "C" fn(*mut c_void, *const c_char),
    on_pcm: extern "C" fn(*mut c_void, *const u8, usize),
    ctx: *mut c_void,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let result = (|| {
            let req: CarLiveStartRequest = if req_json.is_null() {
                CarLiveStartRequest::default()
            } else {
                let raw = c_str_to_string(req_json)?;
                if raw.trim().is_empty() {
                    CarLiveStartRequest::default()
                } else {
                    serde_json::from_str(&raw).map_err(|e| {
                        CarError::invalid_request(format!("invalid live start JSON: {e}"))
                    })?
                }
            };

            let send_ctx = SendCtx(ctx);
            let event_cb = move |event_json: &str| {
                let cleaned = if event_json.as_bytes().contains(&0) {
                    event_json.replace('\0', "")
                } else {
                    event_json.to_owned()
                };
                if let Ok(c_str) = CString::new(cleaned) {
                    on_event(send_ctx.get(), c_str.as_ptr());
                }
            };
            let pcm_cb = move |pcm: &[u8]| {
                if !pcm.is_empty() {
                    on_pcm(send_ctx.get(), pcm.as_ptr(), pcm.len());
                }
            };

            block_on(live_session::start_live(
                CarStore::Ios,
                req,
                event_cb,
                pcm_cb,
            ))
        })();
        into_c_string(wire_live_start_json(result))
    }))
    .unwrap_or_else(|_| panic_error_c_string())
}

/// # Safety
/// `session_id` is null or a NUL-terminated string, and `pcm` is null or points to `len` readable
/// bytes, both for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn ferryx_car_live_push_pcm(
    session_id: *const c_char,
    pcm: *const u8,
    len: usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = c_str_to_string(session_id) else {
            return -1;
        };
        if len == 0 {
            return 0;
        }
        if pcm.is_null() {
            return -1;
        }
        // SAFETY: Caller passes a valid buffer of `len` bytes for the duration of this call.
        let slice = unsafe { std::slice::from_raw_parts(pcm, len) };
        match live_session::push_pcm(&sid, slice) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn ferryx_car_live_barge_in(session_id: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = c_str_to_string(session_id) else {
            return -1;
        };
        match live_session::barge_in(&sid) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn ferryx_car_live_stop(session_id: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = c_str_to_string(session_id) else {
            return -1;
        };
        match live_session::stop_live(&sid) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

/// # Safety
/// `ptr` is null or a string one of these functions returned that has not been freed yet.
#[no_mangle]
pub unsafe extern "C" fn ferryx_car_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `ptr` was allocated by `CString::into_raw` inside this module.
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }));
}
