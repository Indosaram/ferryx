//! Records whether this build ships the signed FerryxMic driver package.
//!
//! `scripts/drivers/stage-mic-drivers.mjs` bundles the driver exactly when the target's signed
//! manifest is committed (and fails the build when the package does not match it), so the
//! manifest's presence is what the host, which may run from a staged copy far from the app
//! bundle, can know about its own installer.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(ferryx_mic_driver_packaged)");
    let target = std::env::var("CARGO_CFG_TARGET_OS").expect("cargo sets the target OS");
    if target != "macos" && target != "windows" {
        return;
    }
    let manifest = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets the manifest dir"),
    )
    .join("../../../src-tauri/resources/drivers")
    .join(&target)
    .join("signed/ferryxmic-signed.json");
    // A missing path makes cargo rerun this script every build, so watch the nearest
    // directory that exists until the manifest appears.
    if let Some(watched) = manifest.ancestors().find(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", watched.display());
    }
    if manifest.is_file() {
        println!("cargo:rustc-cfg=ferryx_mic_driver_packaged");
    }
}
