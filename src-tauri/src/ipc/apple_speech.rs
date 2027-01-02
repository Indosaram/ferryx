//! Cross-platform Apple Speech (`SFSpeechRecognizer`) platform backend registration.
//!
//! On macOS desktop builds, registers an on-device `SFSpeechRecognizer` backend with
//! `ferryx_hub_runtime::voice_call`. On other targets or headless builds, installation is a no-op.

#[cfg(all(target_os = "macos", feature = "desktop", feature = "hub"))]
mod macos {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use block2::RcBlock;
    use ferryx_hub_runtime::voice_call::{register_platform_speech_backend, PlatformSpeechBackend};
    use objc2::msg_send;
    use objc2::rc::{autoreleasepool, Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::{ns_string, NSArray, NSBundle, NSError, NSString, NSURL};

    #[link(name = "Speech", kind = "framework")]
    extern "C" {}

    const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
    const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(45);
    const MAX_VOCABULARY_ENTRIES: usize = 100;

    /// Removes the temporary WAV file created for `SFSpeechURLRecognitionRequest` on drop.
    struct TempWavFile {
        path: PathBuf,
    }

    impl Drop for TempWavFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Returns `true` when the main bundle declares `NSSpeechRecognitionUsageDescription`.
    pub(super) fn has_speech_usage_description() -> bool {
        autoreleasepool(|_| {
            NSBundle::mainBundle()
                .objectForInfoDictionaryKey(ns_string!("NSSpeechRecognitionUsageDescription"))
                .is_some()
        })
    }

    /// Returns `true` only when running inside a real macOS `.app` bundle with a non-empty
    /// `CFBundleIdentifier` (mirroring `ferryx_notify::permission::macos::has_bundle_identity`).
    pub(super) fn has_bundle_identity() -> bool {
        autoreleasepool(|_| {
            let bundle = NSBundle::mainBundle();
            let Some(bundle_id) = bundle.bundleIdentifier() else {
                return false;
            };
            if bundle_id.to_string().is_empty() {
                return false;
            }
            let path_str = bundle.bundlePath().to_string();
            path_str.ends_with(".app") || path_str.contains(".app/")
        })
    }

    /// Guards every `SFSpeechRecognizer` entry point so unbundled processes (such as `cargo test`
    /// binaries, where `tauri-build` embeds `__TEXT,__info_plist` without a `.app` bundle
    /// identity) never trigger a macOS TCC prompt or `SIGABRT`.
    pub(super) fn has_bundled_speech_support() -> bool {
        has_bundle_identity() && has_speech_usage_description()
    }

    pub(super) fn speech_recognizer_class() -> Option<&'static AnyClass> {
        AnyClass::get(c"SFSpeechRecognizer")
    }

    pub(super) fn url_request_class() -> Option<&'static AnyClass> {
        AnyClass::get(c"SFSpeechURLRecognitionRequest")
    }

    fn locale_class() -> Option<&'static AnyClass> {
        AnyClass::get(c"NSLocale")
    }

    pub(super) fn map_auth_status(raw: isize) -> String {
        match raw {
            0 => "not_determined".to_owned(),
            1 => "denied".to_owned(),
            2 => "restricted".to_owned(),
            3 => "authorized".to_owned(),
            _ => "unknown".to_owned(),
        }
    }

    pub(super) struct AppleSpeechBackend;

    impl PlatformSpeechBackend for AppleSpeechBackend {
        fn supported(&self) -> bool {
            has_bundled_speech_support()
                && speech_recognizer_class().is_some()
                && url_request_class().is_some()
        }

        fn auth_status(&self) -> String {
            if !self.supported() {
                return "unsupported".to_owned();
            }
            let Some(cls) = speech_recognizer_class() else {
                return "unsupported".to_owned();
            };
            autoreleasepool(|_| {
                let status: isize = unsafe { msg_send![cls, authorizationStatus] };
                map_auth_status(status)
            })
        }

        fn request_authorization(&self) -> Result<String, String> {
            if !self.supported() {
                return Err(
                    "Apple Speech recognition is not available in this bundle (missing NSSpeechRecognitionUsageDescription)."
                        .to_owned(),
                );
            }
            let Some(cls) = speech_recognizer_class() else {
                return Err("Apple Speech framework is not available on this Mac.".to_owned());
            };
            let (tx, rx) = mpsc::channel::<isize>();
            let tx = Mutex::new(Some(tx));
            let block: RcBlock<dyn Fn(isize)> = RcBlock::new(move |status: isize| {
                if let Ok(mut guard) = tx.lock() {
                    if let Some(sender) = guard.take() {
                        let _ = sender.send(status);
                    }
                }
            });
            autoreleasepool(|_| unsafe {
                let _: () = msg_send![cls, requestAuthorization: &*block];
            });
            let status = rx.recv_timeout(AUTH_TIMEOUT).map_err(|_| {
                "Timed out waiting for Apple Speech recognition authorization.".to_owned()
            })?;
            Ok(map_auth_status(status))
        }

        fn transcribe_wav(
            &self,
            wav: &[u8],
            locale: Option<&str>,
            vocabulary: &[String],
        ) -> Result<String, String> {
            if !self.supported() {
                return Err("Apple Speech recognition is not available in this bundle.".to_owned());
            }

            let mut status = self.auth_status();
            if status == "not_determined" {
                status = self.request_authorization()?;
            }
            match status.as_str() {
                "authorized" => {}
                "denied" => {
                    return Err(
                        "Apple Speech recognition permission was denied. Enable Speech Recognition for Ferryx in System Settings > Privacy & Security > Speech Recognition."
                            .to_owned(),
                    );
                }
                "restricted" => {
                    return Err(
                        "Apple Speech recognition is restricted by device policy on this Mac."
                            .to_owned(),
                    );
                }
                other => {
                    return Err(format!(
                        "Apple Speech recognition is not authorized (status: {other})."
                    ));
                }
            }

            let temp_path = std::env::temp_dir().join(format!(
                "ferryx-apple-stt-{}-{}.wav",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            {
                let mut temp_file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&temp_path)
                    .map_err(|err| {
                        format!("Failed to create temporary WAV for Apple Speech: {err}")
                    })?;
                temp_file.write_all(wav).map_err(|err| {
                    let _ = std::fs::remove_file(&temp_path);
                    format!("Failed to write temporary WAV for Apple Speech: {err}")
                })?;
            }
            let _temp_guard = TempWavFile {
                path: temp_path.clone(),
            };

            autoreleasepool(|_| {
                let recognizer_cls = speech_recognizer_class().ok_or_else(|| {
                    "Apple Speech framework is not available on this Mac.".to_owned()
                })?;
                let trimmed_locale = locale.map(str::trim).filter(|value| !value.is_empty());

                let recognizer: Option<Retained<AnyObject>> = if let Some(locale_id) =
                    trimmed_locale
                {
                    let locale_cls = locale_class()
                        .ok_or_else(|| "NSLocale class is unavailable on this Mac.".to_owned())?;
                    let ns_locale_id = NSString::from_str(locale_id);
                    let ns_locale: Option<Retained<AnyObject>> = unsafe {
                        msg_send![locale_cls, localeWithLocaleIdentifier: &*ns_locale_id]
                    };
                    let ns_locale = ns_locale.ok_or_else(|| {
                        format!("Apple Speech could not resolve locale `{locale_id}`.")
                    })?;
                    unsafe {
                        let alloc: Allocated<AnyObject> = msg_send![recognizer_cls, alloc];
                        msg_send![alloc, initWithLocale: &*ns_locale]
                    }
                } else {
                    unsafe {
                        let alloc: Allocated<AnyObject> = msg_send![recognizer_cls, alloc];
                        msg_send![alloc, init]
                    }
                };
                let recognizer = recognizer.ok_or_else(|| match trimmed_locale {
                    Some(loc) => format!("Apple Speech does not support locale `{loc}`."),
                    None => {
                        "Apple Speech recognizer could not be initialized for the system locale."
                            .to_owned()
                    }
                })?;

                let is_available: Bool = unsafe { msg_send![&*recognizer, isAvailable] };
                if !is_available.as_bool() {
                    return Err(
                        "Apple Speech recognizer is currently unavailable on this Mac.".to_owned(),
                    );
                }

                let supports_on_device: Bool =
                    unsafe { msg_send![&*recognizer, supportsOnDeviceRecognition] };
                if !supports_on_device.as_bool() {
                    return Err(match trimmed_locale {
                        Some(loc) => format!(
                            "On-device Apple Speech recognition is not available for locale `{loc}`. Download the dictation language in System Settings > Keyboard > Dictation or switch STT engines."
                        ),
                        None => "On-device Apple Speech recognition is not available for the current locale on this Mac. Download the dictation language in System Settings > Keyboard > Dictation or switch STT engines.".to_owned(),
                    });
                }

                let path_str = temp_path
                    .to_str()
                    .ok_or_else(|| "Temporary WAV path is not valid UTF-8.".to_owned())?;
                let ns_path = NSString::from_str(path_str);
                let file_url = NSURL::fileURLWithPath(&ns_path);
                let req_cls = url_request_class().ok_or_else(|| {
                    "SFSpeechURLRecognitionRequest class is unavailable on this Mac.".to_owned()
                })?;
                let request: Option<Retained<AnyObject>> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![req_cls, alloc];
                    msg_send![alloc, initWithURL: &*file_url]
                };
                let request = request.ok_or_else(|| {
                    "Failed to initialize SFSpeechURLRecognitionRequest.".to_owned()
                })?;

                unsafe {
                    let _: () = msg_send![&*request, setRequiresOnDeviceRecognition: Bool::YES];
                    let _: () = msg_send![&*request, setShouldReportPartialResults: Bool::NO];
                }

                let vocab_ns: Vec<Retained<NSString>> = vocabulary
                    .iter()
                    .map(|term| term.trim())
                    .filter(|term| !term.is_empty())
                    .take(MAX_VOCABULARY_ENTRIES)
                    .map(NSString::from_str)
                    .collect();
                if !vocab_ns.is_empty() {
                    let contextual = NSArray::from_retained_slice(&vocab_ns);
                    unsafe {
                        let _: () = msg_send![&*request, setContextualStrings: &*contextual];
                    }
                }

                let (tx, rx) = mpsc::channel::<Result<String, String>>();
                let tx = Mutex::new(Some(tx));
                let handler: RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> =
                    RcBlock::new(move |result: *mut AnyObject, error: *mut NSError| {
                        autoreleasepool(|_| {
                            let outcome = if !result.is_null() {
                                let is_final: Bool = unsafe { msg_send![result, isFinal] };
                                if is_final.as_bool() {
                                    let best: Option<Retained<AnyObject>> =
                                        unsafe { msg_send![result, bestTranscription] };
                                    let text = best
                                        .and_then(|transcription| {
                                            let formatted: Option<Retained<NSString>> = unsafe {
                                                msg_send![&*transcription, formattedString]
                                            };
                                            formatted.map(|s| s.to_string())
                                        })
                                        .unwrap_or_default();
                                    Ok(text)
                                } else if !error.is_null() {
                                    let desc =
                                        unsafe { (*error).localizedDescription() }.to_string();
                                    Err(format!("Apple Speech recognition failed: {desc}"))
                                } else {
                                    return;
                                }
                            } else if !error.is_null() {
                                let desc = unsafe { (*error).localizedDescription() }.to_string();
                                Err(format!("Apple Speech recognition failed: {desc}"))
                            } else {
                                return;
                            };
                            if let Ok(mut guard) = tx.lock() {
                                if let Some(sender) = guard.take() {
                                    let _ = sender.send(outcome);
                                }
                            }
                        });
                    });

                let task: Option<Retained<AnyObject>> = unsafe {
                    msg_send![
                        &*recognizer,
                        recognitionTaskWithRequest: &*request,
                        resultHandler: &*handler
                    ]
                };
                let task = task
                    .ok_or_else(|| "Apple Speech failed to start a recognition task.".to_owned())?;

                match rx.recv_timeout(TRANSCRIBE_TIMEOUT) {
                    Ok(outcome) => outcome,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        unsafe {
                            let _: () = msg_send![&*task, cancel];
                        }
                        Err("Apple Speech recognition timed out after 45 seconds.".to_owned())
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        unsafe {
                            let _: () = msg_send![&*task, cancel];
                        }
                        Err("Apple Speech recognition callback terminated unexpectedly.".to_owned())
                    }
                }
            })
        }
    }

    pub fn install() {
        register_platform_speech_backend(Arc::new(AppleSpeechBackend));
    }
}

/// Registers the platform local speech recognition backend once at desktop startup.
/// No-op on non-macOS or headless builds.
pub fn install_platform_speech_backend() {
    #[cfg(all(target_os = "macos", feature = "desktop", feature = "hub"))]
    macos::install();
}

#[cfg(all(test, target_os = "macos", feature = "desktop", feature = "hub"))]
mod tests {
    use ferryx_hub_runtime::voice_call::PlatformSpeechBackend;

    use super::macos::{
        has_bundled_speech_support, has_speech_usage_description, map_auth_status,
        speech_recognizer_class, url_request_class, AppleSpeechBackend,
    };

    #[test]
    fn maps_apple_speech_authorization_statuses() {
        assert_eq!(map_auth_status(0), "not_determined");
        assert_eq!(map_auth_status(1), "denied");
        assert_eq!(map_auth_status(2), "restricted");
        assert_eq!(map_auth_status(3), "authorized");
        assert_eq!(map_auth_status(99), "unknown");
    }

    #[test]
    fn speech_framework_classes_and_info_plist_are_linked_while_unbundled_tests_guard_tcc() {
        assert!(speech_recognizer_class().is_some());
        assert!(url_request_class().is_some());
        assert!(has_speech_usage_description());
        assert!(!has_bundled_speech_support());
        let backend = AppleSpeechBackend;
        assert!(!backend.supported());
        assert_eq!(backend.auth_status(), "unsupported");
    }
}
