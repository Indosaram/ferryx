//! Provider requests identify themselves with the app's version, not this crate's.

fn main() {
    let manifest = "../../src-tauri/Cargo.toml";
    println!("cargo:rerun-if-changed={manifest}");
    let text = std::fs::read_to_string(manifest).expect("read the ferryx manifest");
    let version = text
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("the ferryx package version");
    println!("cargo:rustc-env=FERRYX_APP_VERSION={version}");
}
