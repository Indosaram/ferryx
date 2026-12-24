//! Builds and links libghostty-vt for every crate in the graph: this package owns
//! `links = "ghostty-vt"`. `FERRYX_GHOSTTY_VT_PREFIX` names a prefix that already contains
//! `lib/` and `include/` from `zig build -Demit-lib-vt`; otherwise the library is built from
//! the pinned submodule under `src-tauri`.

#[path = "../../src-tauri/native_terminal/build_ghostty.rs"]
#[allow(dead_code)]
mod build_ghostty;

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=FERRYX_GHOSTTY_VT_PREFIX");
    match env::var("FERRYX_GHOSTTY_VT_PREFIX") {
        Ok(prefix) => {
            let target = env::var("TARGET").expect("TARGET");
            let lib_dir = PathBuf::from(prefix).join("lib");
            let (_, stem) =
                build_ghostty::resolve_static_lib(&lib_dir, &target).unwrap_or_else(|e| fail(&e));
            println!("cargo:rustc-link-lib=static={stem}");
            println!("cargo:rustc-link-search=native={}", lib_dir.display());
        }
        Err(_) => {
            let manifest =
                PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
            let src_tauri = manifest
                .parent()
                .and_then(Path::parent)
                .expect("crates/ferryx-vt lies two levels below the repository root")
                .join("src-tauri");
            build_ghostty::build_ghostty_vt(&src_tauri).unwrap_or_else(|e| fail(&e));
        }
    }
}

fn fail(e: &str) -> ! {
    eprintln!("\n[ferryx-vt] {e}\n");
    std::process::exit(1);
}
