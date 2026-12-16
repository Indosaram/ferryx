//! Marks the standalone helper build, so code it compiles but never runs (the desktop's helper
//! drain in `hygiene.rs`) can be left out of it.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(ferryx_remote_helper)");
    println!("cargo::rustc-cfg=ferryx_remote_helper");
}
