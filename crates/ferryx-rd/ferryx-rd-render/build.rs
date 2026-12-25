//! Windows MAX_PATH guard for the `voice-processing` feature.
//!
//! webrtc-audio-processing-sys builds the bundled WebRTC and abseil sources with meson inside its
//! OUT_DIR, and MSVC's cl.exe cannot open a source path longer than 259 characters. The deepest
//! one sits 220 characters below the cargo target directory, so a long target directory fails
//! minutes later inside meson with C1083. Fail here instead, saying what to change.

use std::env;
use std::path::PathBuf;

/// The deepest bundled source, as cl.exe is handed it, below the sys crate's build directory.
const DEEPEST_SOURCE: &str = r"webrtc-audio-processing-sys-0123456789abcdef\out\webrtc-audio-processing-build\..\webrtc-audio-processing\subprojects\abseil-cpp-20240722.0\absl\container\internal\hashtablez_sampler_force_weak_definition.cc";
const MAX_PATH_CHARS: usize = 259;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|target_env| target_env == "msvc");
    if !msvc || env::var_os("CARGO_FEATURE_VOICE_PROCESSING").is_none() {
        return;
    }
    // OUT_DIR is <target dir>[\<triple>]\<profile>\build\ followed by <package>-<hash>\out, or by
    // <package>\<hash>\out in cargo's newer layout; the two are equally long.
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let build_dir = out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .expect("OUT_DIR sits below the build directory");
    let deepest = build_dir.join(DEEPEST_SOURCE);
    let length = deepest.to_string_lossy().chars().count();
    assert!(
        length <= MAX_PATH_CHARS,
        "voice-processing on Windows: the bundled WebRTC build would hand cl.exe {} ({length} \
         characters, MAX_PATH allows {MAX_PATH_CHARS}). Build with a shorter cargo target \
         directory, for example CARGO_TARGET_DIR=C:\\t.",
        deepest.display(),
    );
}
