//! Daemon handshakes, control Hello replies, upgrade checks, and staged runtime keys report
//! the app's version, not this crate's.

#[path = "../ferryx-remote-rd-gateway/build_ffmpeg.rs"]
mod build_ffmpeg;

fn main() {
    if std::env::var_os("CARGO_FEATURE_REMOTE_DESKTOP").is_some() {
        build_ffmpeg::dev_rpath();
    }
    let manifest = "../../src-tauri/Cargo.toml";
    println!("cargo:rerun-if-changed={manifest}");
    let text = std::fs::read_to_string(manifest).expect("read the app manifest");
    let version = text
        .lines()
        .skip_while(|line| line.trim() != "[package]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .find_map(|line| line.trim().strip_prefix("version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .filter(|version| !version.is_empty())
        .expect("the app manifest names a non-empty package version");
    println!("cargo:rustc-env=FERRYX_APP_VERSION={version}");
}
