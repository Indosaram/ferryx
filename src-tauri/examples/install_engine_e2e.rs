//! Release check for a published browser engine: runs the app's download and install path
//! (`cmd_browser_engine_install` without Tauri) against the live manifest, into the data dir
//! given as the first argument. `FERRYX_BROWSER_ENGINE_MANIFEST_URL` points it at another
//! manifest.
//!
//!   cargo run --manifest-path src-tauri/Cargo.toml --example install_engine_e2e -- <data dir>
//!
//! Exits 0 once the engine is verified and unpacked, 1 with the typed reason otherwise.
use ferryx_lib::browser::{cef_engine::ENGINE_EXE, engine_install as ei};
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let data_dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: install_engine_e2e <data dir>"),
    );
    println!("manifest url: {}", ei::manifest_url());
    println!(
        "status before: {}",
        serde_json::to_string(&ei::status(&data_dir, ENGINE_EXE)).unwrap()
    );
    let client = ei::http_client(ei::CONNECT_TIMEOUT, ei::READ_TIMEOUT).expect("client");
    let mut last = 0u64;
    let mut progress = move |received: u64, total: u64| {
        let pct = received * 100 / total.max(1);
        if pct >= last + 25 || received == total {
            last = pct;
            println!("download {received}/{total} ({pct}%)");
        }
    };
    let downloaded = match ei::download(&client, &data_dir, &mut progress).await {
        Ok(d) => d,
        Err(e) => {
            println!(
                "DOWNLOAD FAILED {}",
                serde_json::to_string(&e).unwrap_or_default()
            );
            std::process::exit(1);
        }
    };
    println!(
        "verified download: version {} sha256 {}",
        downloaded.version, downloaded.sha256
    );
    let dir = ei::install_archive(
        &downloaded.path,
        &data_dir,
        &downloaded.version,
        &downloaded.sha256,
        ENGINE_EXE,
    );
    let _ = std::fs::remove_file(&downloaded.path);
    match dir {
        Ok(dir) => println!("installed into {}", dir.display()),
        Err(e) => {
            println!(
                "INSTALL FAILED {}",
                serde_json::to_string(&e).unwrap_or_default()
            );
            std::process::exit(1);
        }
    }
    println!(
        "status after: {}",
        serde_json::to_string(&ei::status(&data_dir, ENGINE_EXE)).unwrap()
    );
}
