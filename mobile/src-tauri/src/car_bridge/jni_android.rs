//! JNI exports for Android Auto (`com.ferryx.mobile.auto.CarRustBridge`) and Android
//! `LiveVoiceForegroundService` delegation (`#[cfg(target_os = "android")]`).
//!
//! Every Android Auto JNI entry point accepts an explicit Android `Context` and constructs
//! [`CarStore::android_from_jni`] directly from `(JNIEnv, &JObject)` without touching
//! `ndk_context`, so cold-start Android Auto services work even when `MainActivity` has never run.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use jni::objects::{JByteArray, JClass, JObject, JString, JValue};
use jni::sys::jint;
use jni::JNIEnv;
use tokio::sync::oneshot;

use super::client::{
    CarAnswerDecisionRequest, CarClient, CarRecentMessagesRequest, CarTurnRequest,
};
use super::credentials::{android::AndroidContextHandle, CarStore};
use super::live_session::{self, CarLiveStartRequest, CarLiveStartResponse};
use super::{
    emit_live_event_to_app, wire_answer_decision_json, wire_decisions_json, wire_live_start_json,
    wire_recent_messages_json, wire_status_json, wire_turn_json, CarError, CarErrorCode,
};

const FOREGROUND_SERVICE_CLASS: &str = "com.ferryx.mobile.auto.LiveVoiceForegroundService";
const FOREGROUND_START_WAIT: Duration = Duration::from_secs(20);

type PendingStartTx = oneshot::Sender<Result<CarLiveStartResponse, CarError>>;
static PENDING_FOREGROUND_START: OnceLock<Mutex<Option<PendingStartTx>>> = OnceLock::new();

fn pending_start_slot() -> &'static Mutex<Option<PendingStartTx>> {
    PENDING_FOREGROUND_START.get_or_init(|| Mutex::new(None))
}

fn notify_pending_foreground_start(result: &Result<CarLiveStartResponse, CarError>) {
    if let Some(tx) = pending_start_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        let _ = tx.send(result.clone());
    }
}

fn jstring_from_str<'local>(env: &mut JNIEnv<'local>, text: &str) -> JString<'local> {
    env.new_string(text).unwrap_or_else(|_| {
        let _ = env.exception_clear();
        JString::from(JObject::null())
    })
}

fn read_jstring(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Result<String, CarError> {
    if value.is_null() {
        return Err(CarError::invalid_request("null Java string argument"));
    }
    env.get_string(value).map(String::from).map_err(|_| {
        let _ = env.exception_clear();
        CarError::invalid_request("failed to read Java UTF-8 string")
    })
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeStatus<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) -> JString<'local> {
    let json = catch_unwind(AssertUnwindSafe(|| {
        let status = match CarStore::android_from_jni(&mut env, &context) {
            Ok(store) => {
                let client = CarClient::new(store);
                live_session::car_runtime().block_on(client.status())
            }
            Err(err) => super::CarBridgeStatus {
                signed_in: false,
                mode: None,
                host_label: None,
                live_available: false,
                live_provider: None,
                pending_decision_count: 0,
                error_code: Some(err.code),
                error_message: Some(err.message),
            },
        };
        wire_status_json(&status, true)
    }))
    .unwrap_or_else(|_| {
        r#"{"signedIn":false,"liveAvailable":false,"liveVoiceAvailable":false,"pendingDecisionCount":0,"errorCode":"BAD_REPLY","errorMessage":"internal panic","error":"internal panic"}"#
            .to_owned()
    });
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeSendTurn<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    req_json: JString<'local>,
) -> JString<'local> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = CarStore::android_from_jni(&mut env, &context)?;
        let raw = read_jstring(&mut env, &req_json)?;
        let req: CarTurnRequest = serde_json::from_str(&raw)
            .map_err(|e| CarError::invalid_request(format!("invalid turn request JSON: {e}")))?;
        let client = CarClient::new(store);
        live_session::car_runtime().block_on(client.send_turn(req))
    }))
    .unwrap_or_else(|_| Err(CarError::new(CarErrorCode::BadReply, "internal panic")));
    let json = wire_turn_json(result);
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeListRecentMessages<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    req_json: JString<'local>,
) -> JString<'local> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = CarStore::android_from_jni(&mut env, &context)?;
        let req: CarRecentMessagesRequest = if req_json.is_null() {
            CarRecentMessagesRequest::default()
        } else {
            let raw = read_jstring(&mut env, &req_json)?;
            if raw.trim().is_empty() {
                CarRecentMessagesRequest::default()
            } else {
                serde_json::from_str(&raw).map_err(|e| {
                    CarError::invalid_request(format!("invalid recent messages JSON: {e}"))
                })?
            }
        };
        let client = CarClient::new(store);
        live_session::car_runtime().block_on(client.list_recent_messages_in_thread(
            req.limit,
            req.thread_id.as_deref(),
            req.thread_title.as_deref(),
        ))
    }))
    .unwrap_or_else(|_| Err(CarError::new(CarErrorCode::BadReply, "internal panic")));
    let json = wire_recent_messages_json(result);
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeListDecisions<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) -> JString<'local> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = CarStore::android_from_jni(&mut env, &context)?;
        let client = CarClient::new(store);
        live_session::car_runtime().block_on(client.list_decisions())
    }))
    .unwrap_or_else(|_| Err(CarError::new(CarErrorCode::BadReply, "internal panic")));
    let json = wire_decisions_json(result);
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeAnswerDecision<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    req_json: JString<'local>,
) -> JString<'local> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = CarStore::android_from_jni(&mut env, &context)?;
        let raw = read_jstring(&mut env, &req_json)?;
        let req: CarAnswerDecisionRequest = serde_json::from_str(&raw)
            .map_err(|e| CarError::invalid_request(format!("invalid answer decision JSON: {e}")))?;
        let client = CarClient::new(store);
        live_session::car_runtime().block_on(client.answer_decision(
            &req.session_ref,
            &req.prompt_id,
            req.screen_revision.as_deref(),
            req.option_index,
        ))
    }))
    .unwrap_or_else(|_| Err(CarError::new(CarErrorCode::BadReply, "internal panic")));
    let json = wire_answer_decision_json(result);
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeLiveStart<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    req_json: JString<'local>,
    callback: JObject<'local>,
) -> JString<'local> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = CarStore::android_from_jni(&mut env, &context)?;
        let req: CarLiveStartRequest = if req_json.is_null() {
            CarLiveStartRequest::default()
        } else {
            let raw = read_jstring(&mut env, &req_json)?;
            if raw.trim().is_empty() {
                CarLiveStartRequest::default()
            } else {
                serde_json::from_str(&raw).map_err(|e| {
                    CarError::invalid_request(format!("invalid live start JSON: {e}"))
                })?
            }
        };

        if callback.is_null() {
            return Err(CarError::invalid_request("Live Voice callback is null"));
        }
        let vm = Arc::new(
            env.get_java_vm()
                .map_err(|_| CarError::store_failed("failed to acquire JavaVM"))?,
        );
        let cb_ref = Arc::new(
            env.new_global_ref(&callback)
                .map_err(|_| CarError::store_failed("failed to retain Live Voice callback ref"))?,
        );

        let vm_event = Arc::clone(&vm);
        let cb_event = Arc::clone(&cb_ref);
        let on_event = move |event_json: &str| {
            // Also forward LiveVoiceServerEvent to the Tauri webview if active.
            emit_live_event_to_app(event_json);
            let Ok(mut guard) = vm_event.attach_current_thread() else {
                return;
            };
            let env: &mut JNIEnv = &mut guard;
            if let Ok(j_str) = env.new_string(event_json) {
                let res = env.call_method(
                    cb_event.as_obj(),
                    "onEventJson",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&j_str)],
                );
                if res.is_err() {
                    let _ = env.exception_clear();
                }
                let _ = env.delete_local_ref(JObject::from(j_str));
            }
        };

        let vm_pcm = Arc::clone(&vm);
        let cb_pcm = Arc::clone(&cb_ref);
        let on_pcm = move |pcm: &[u8]| {
            if pcm.is_empty() {
                return;
            }
            let Ok(mut guard) = vm_pcm.attach_current_thread() else {
                return;
            };
            let env: &mut JNIEnv = &mut guard;
            if let Ok(j_bytes) = env.byte_array_from_slice(pcm) {
                let res = env.call_method(
                    cb_pcm.as_obj(),
                    "onAudioPcm",
                    "([B)V",
                    &[JValue::Object(&j_bytes)],
                );
                if res.is_err() {
                    let _ = env.exception_clear();
                }
                let _ = env.delete_local_ref(JObject::from(j_bytes));
            }
        };

        live_session::car_runtime().block_on(live_session::start_live(store, req, on_event, on_pcm))
    }))
    .unwrap_or_else(|_| Err(CarError::new(CarErrorCode::BadReply, "internal panic")));

    notify_pending_foreground_start(&result);
    let json = wire_live_start_json(result);
    jstring_from_str(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeLivePushPcm<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    session_id: JString<'local>,
    pcm: JByteArray<'local>,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = read_jstring(&mut env, &session_id) else {
            return -1;
        };
        if pcm.is_null() {
            return -1;
        }
        let Ok(bytes) = env.convert_byte_array(&pcm) else {
            let _ = env.exception_clear();
            return -1;
        };
        match live_session::push_pcm(&sid, &bytes) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeLiveBargeIn<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    session_id: JString<'local>,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = read_jstring(&mut env, &session_id) else {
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
pub extern "system" fn Java_com_ferryx_mobile_auto_CarRustBridge_nativeLiveStop<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    session_id: JString<'local>,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(sid) = read_jstring(&mut env, &session_id) else {
            return -1;
        };
        match live_session::stop_live(&sid) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

// --- Tauri command delegation to Android `LiveVoiceForegroundService` ---

/// Starts `com.ferryx.mobile.auto.LiveVoiceForegroundService.start(context, requestJson)` and
/// awaits the `CarLiveStartResponse` handed back by its `CarRustBridge.nativeLiveStart` call.
pub(crate) async fn start_via_foreground_service(
    req: CarLiveStartRequest,
) -> Result<CarLiveStartResponse, CarError> {
    let request_json = serde_json::to_string(&req)
        .map_err(|_| CarError::invalid_request("failed to encode Live Voice start request"))?;

    let (tx, rx) = oneshot::channel();
    {
        let mut slot = pending_start_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(tx);
    }

    let started = tokio::task::spawn_blocking(move || -> Result<bool, CarError> {
        let handle = AndroidContextHandle::from_ndk_context()?;
        handle.with_class(FOREGROUND_SERVICE_CLASS, |env, class, context| {
            let j_req = env.new_string(&request_json)?;
            let ok = env
                .call_static_method(
                    class,
                    "start",
                    "(Landroid/content/Context;Ljava/lang/String;)Z",
                    &[JValue::Object(context), JValue::Object(&j_req)],
                )?
                .z()?;
            let _ = env.delete_local_ref(JObject::from(j_req));
            Ok(ok)
        })
    })
    .await
    .map_err(|e| {
        CarError::store_failed(format!("Android foreground service worker failed: {e}"))
    })??;

    if !started {
        let _ = pending_start_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        return Err(CarError::new(
            CarErrorCode::LiveUnavailable,
            "Android Live Voice foreground service could not start (check microphone permission).",
        ));
    }

    match tokio::time::timeout(FOREGROUND_START_WAIT, rx).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => Err(CarError::new(
            CarErrorCode::LiveUnavailable,
            "Android Live Voice foreground service stopped before connecting.",
        )),
        Err(_) => {
            let _ = pending_start_slot()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            Err(CarError::new(
                CarErrorCode::Timeout,
                "Timed out waiting for Android Live Voice foreground service to connect.",
            ))
        }
    }
}

pub(crate) fn foreground_service_barge_in() -> bool {
    let Ok(handle) = AndroidContextHandle::from_ndk_context() else {
        return false;
    };
    handle
        .with_class(FOREGROUND_SERVICE_CLASS, |env, class, context| {
            env.call_static_method(
                class,
                "bargeIn",
                "(Landroid/content/Context;)Z",
                &[JValue::Object(context)],
            )?
            .z()
        })
        .unwrap_or(false)
}

pub(crate) fn foreground_service_set_muted(muted: bool) -> bool {
    let Ok(handle) = AndroidContextHandle::from_ndk_context() else {
        return false;
    };
    handle
        .with_class(FOREGROUND_SERVICE_CLASS, |env, class, context| {
            env.call_static_method(
                class,
                "setMuted",
                "(Landroid/content/Context;Z)Z",
                &[JValue::Object(context), JValue::Bool(u8::from(muted))],
            )?
            .z()
        })
        .unwrap_or(false)
}

pub(crate) fn foreground_service_stop() -> bool {
    let Ok(handle) = AndroidContextHandle::from_ndk_context() else {
        return false;
    };
    handle
        .with_class(FOREGROUND_SERVICE_CLASS, |env, class, context| {
            env.call_static_method(
                class,
                "stop",
                "(Landroid/content/Context;)Z",
                &[JValue::Object(context)],
            )?
            .z()
        })
        .unwrap_or(false)
}
