//! Shared by the build scripts of the crates whose test binaries link FFmpeg through this gateway
//! (its agent session decodes the host's video for screenshots).

/// Lets the dev and test binaries of the calling package load FFmpeg from `FFMPEG_DIR`, as
/// src-tauri/build.rs does for its own: a link argument reaches only the package that prints it.
/// `DYLD_FALLBACK_LIBRARY_PATH` cannot replace it, since macOS drops the variable whenever a
/// system program such as /bin/bash starts the test. Windows finds the DLLs on `PATH`, and a
/// release build never gets the absolute path.
pub fn dev_rpath() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    let unix = matches!(
        std::env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("macos" | "linux")
    );
    if !unix || std::env::var("PROFILE").as_deref() != Ok("debug") {
        return;
    }
    if let Some(dir) = std::env::var_os("FFMPEG_DIR") {
        let lib = std::path::Path::new(&dir).join("lib");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
    }
}
