//! Native mobile haptics bridge (`trigger_haptic`).
//!
//! - **iOS**: calls `UISelectionFeedbackGenerator`, `UIImpactFeedbackGenerator`, and
//!   `UINotificationFeedbackGenerator` on the main thread via `objc2-ui-kit`.
//! - **Android**: calls `com.ferryx.mobile.HapticsBridge.trigger(context, style)` via JNI
//!   (`mobile/android-templates/HapticsBridge.kt`).
//! - **Non-mobile hosts**: no-op returning `Ok(())` so host `cargo test` runs cleanly.

use serde::{Deserialize, Serialize};

/// Semantic haptic feedback style requested by the webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HapticStyle {
    Selection,
    Light,
    Medium,
    Heavy,
    Success,
    Warning,
    Error,
}

impl HapticStyle {
    /// Canonical lowercase wire name shared with Android's `HapticsBridge.kt`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Light => "light",
            Self::Medium => "medium",
            Self::Heavy => "heavy",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Triggers one native haptic pulse on iOS or Android; no-op on non-mobile targets.
#[tauri::command]
pub fn trigger_haptic(style: HapticStyle) -> Result<(), String> {
    trigger_platform(style)
}

#[cfg(target_os = "ios")]
fn trigger_platform(style: HapticStyle) -> Result<(), String> {
    use objc2::MainThreadMarker;
    use objc2_ui_kit::{
        UIImpactFeedbackGenerator, UIImpactFeedbackStyle, UINotificationFeedbackGenerator,
        UINotificationFeedbackType, UISelectionFeedbackGenerator,
    };

    let fire = move |mtm: MainThreadMarker| match style {
        HapticStyle::Selection => {
            let generator = UISelectionFeedbackGenerator::new(mtm);
            generator.prepare();
            generator.selectionChanged();
        }
        HapticStyle::Light => {
            let generator =
                UIImpactFeedbackGenerator::initWithStyle(mtm.alloc(), UIImpactFeedbackStyle::Light);
            generator.prepare();
            generator.impactOccurred();
        }
        HapticStyle::Medium => {
            let generator = UIImpactFeedbackGenerator::initWithStyle(
                mtm.alloc(),
                UIImpactFeedbackStyle::Medium,
            );
            generator.prepare();
            generator.impactOccurred();
        }
        HapticStyle::Heavy => {
            let generator =
                UIImpactFeedbackGenerator::initWithStyle(mtm.alloc(), UIImpactFeedbackStyle::Heavy);
            generator.prepare();
            generator.impactOccurred();
        }
        HapticStyle::Success => {
            let generator = UINotificationFeedbackGenerator::new(mtm);
            generator.prepare();
            generator.notificationOccurred(UINotificationFeedbackType::Success);
        }
        HapticStyle::Warning => {
            let generator = UINotificationFeedbackGenerator::new(mtm);
            generator.prepare();
            generator.notificationOccurred(UINotificationFeedbackType::Warning);
        }
        HapticStyle::Error => {
            let generator = UINotificationFeedbackGenerator::new(mtm);
            generator.prepare();
            generator.notificationOccurred(UINotificationFeedbackType::Error);
        }
    };

    if let Some(mtm) = MainThreadMarker::new() {
        fire(mtm);
        Ok(())
    } else {
        // Dispatch asynchronously on the main queue when invoked from a worker thread.
        dispatch_on_main(fire)
    }
}

#[cfg(target_os = "ios")]
fn dispatch_on_main(
    f: impl FnOnce(objc2::MainThreadMarker) + Send + 'static,
) -> Result<(), String> {
    use block2::RcBlock;
    use std::ffi::c_void;
    use std::sync::Mutex;

    #[link(name = "System")]
    extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
    }

    extern "C" fn run_box(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: pointer was allocated via `Box::into_raw` below and runs exactly once.
        let slot: Box<Mutex<Option<Box<dyn FnOnce(objc2::MainThreadMarker) + Send>>>> =
            unsafe { Box::from_raw(ctx.cast()) };
        if let (Ok(mut guard), Some(mtm)) = (slot.lock(), objc2::MainThreadMarker::new()) {
            if let Some(callback) = guard.take() {
                callback(mtm);
            }
        };
    }

    let _ = RcBlock::new(|| {});
    let boxed: Box<Mutex<Option<Box<dyn FnOnce(objc2::MainThreadMarker) + Send>>>> =
        Box::new(Mutex::new(Some(Box::new(f))));
    let raw = Box::into_raw(boxed).cast();
    // SAFETY: `_dispatch_main_q` is the process main queue and `run_box` reclaims `raw`.
    unsafe {
        dispatch_async_f(&_dispatch_main_q, raw, run_box);
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn trigger_platform(style: HapticStyle) -> Result<(), String> {
    use jni::objects::{JClass, JObject, JValue};
    use jni::{JNIEnv, JavaVM};

    const BRIDGE_CLASS: &str = "com.ferryx.mobile.HapticsBridge";

    let context = ndk_context::android_context();
    // SAFETY: ndk-context hands out the process JavaVM and application/activity context.
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) }
        .map_err(|e| format!("haptics JVM unavailable: {e}"))?;
    let app_context = unsafe { JObject::from_raw(context.context().cast()) };
    let mut guard = vm
        .attach_current_thread()
        .map_err(|e| format!("haptics attach failed: {e}"))?;
    let env: &mut JNIEnv = &mut guard;
    let result = (|| -> jni::errors::Result<()> {
        let loader = env
            .call_method(
                &app_context,
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                &[],
            )?
            .l()?;
        let class_name = env.new_string(BRIDGE_CLASS)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&class_name)],
            )?
            .l()?;
        let style_str = env.new_string(style.as_str())?;
        env.call_static_method(
            &JClass::from(class),
            "trigger",
            "(Landroid/content/Context;Ljava/lang/String;)V",
            &[JValue::Object(&app_context), JValue::Object(&style_str)],
        )?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = env.exception_clear();
        return Err(format!("haptics bridge error: {err}"));
    }
    Ok(())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn trigger_platform(_style: HapticStyle) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haptic_style_serializes_as_camel_case() {
        let cases = [
            (HapticStyle::Selection, "selection"),
            (HapticStyle::Light, "light"),
            (HapticStyle::Medium, "medium"),
            (HapticStyle::Heavy, "heavy"),
            (HapticStyle::Success, "success"),
            (HapticStyle::Warning, "warning"),
            (HapticStyle::Error, "error"),
        ];
        for (style, expected) in cases {
            assert_eq!(style.as_str(), expected);
            let json = serde_json::to_string(&style).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            let round_trip: HapticStyle = serde_json::from_str(&json).unwrap();
            assert_eq!(round_trip, style);
        }
    }

    #[test]
    fn trigger_haptic_is_noop_on_non_mobile_host() {
        for style in [
            HapticStyle::Selection,
            HapticStyle::Light,
            HapticStyle::Medium,
            HapticStyle::Heavy,
            HapticStyle::Success,
            HapticStyle::Warning,
            HapticStyle::Error,
        ] {
            assert_eq!(trigger_haptic(style), Ok(()));
        }
    }

    #[test]
    fn android_kotlin_bridge_matches_all_wire_names() {
        let kt = include_str!("../../android-templates/HapticsBridge.kt");
        assert!(kt.contains("fun trigger(context: Context, style: String)"));
        for wire in [
            "\"selection\"",
            "\"light\"",
            "\"medium\"",
            "\"heavy\"",
            "\"success\"",
            "\"warning\"",
            "\"error\"",
        ] {
            assert!(
                kt.contains(wire),
                "missing wire name {wire} in HapticsBridge.kt"
            );
        }
    }
}
