fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Smaller downloads: lld folds identical functions and packs the relocation table, which
    // Android reads since version 6.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--icf=all");
        println!("cargo:rustc-cdylib-link-arg=-Wl,--pack-dyn-relocs=android");
    }
}
