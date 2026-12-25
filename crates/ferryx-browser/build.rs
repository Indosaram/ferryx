//! The engine downloader identifies itself with the app's version, not this crate's.

fn main() {
    let manifest = "../../src-tauri/Cargo.toml";
    println!("cargo:rerun-if-changed={manifest}");
    let text = std::fs::read_to_string(manifest).expect("read the app manifest");
    let version = text
        .lines()
        .skip_while(|line| *line != "[package]")
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("the app manifest names a package version");
    println!("cargo:rustc-env=FERRYX_APP_VERSION={version}");
}
