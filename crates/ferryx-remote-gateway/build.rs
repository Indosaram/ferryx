#[path = "../ferryx-remote-rd-gateway/build_ffmpeg.rs"]
mod build_ffmpeg;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_REMOTE_DESKTOP").is_some() {
        build_ffmpeg::dev_rpath();
    }
}
