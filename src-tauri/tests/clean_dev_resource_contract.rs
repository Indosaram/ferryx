use serde_json::Value;

const TAURI_CONF: &str = include_str!("../tauri.conf.json");

#[test]
fn clean_dev_builds_the_frontend_and_bundles_no_web_client() {
    let config: Value = serde_json::from_str(TAURI_CONF).expect("parse tauri.conf.json");

    assert_eq!(
        config["build"]["beforeDevCommand"], "bun scripts/dev-frontend.mjs",
        "clean dev must use the owned frontend runner before tauri-build validates the frontend"
    );
    assert!(
        config["bundle"]["resources"].get("../ui/dist").is_none(),
        "the gateway serves no web client, so bundles carry no second copy of the frontend"
    );
}
