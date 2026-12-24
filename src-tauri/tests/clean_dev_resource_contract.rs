use serde_json::Value;

const TAURI_CONF: &str = include_str!("../tauri.conf.json");
const OFFLINE_MHC_CONF: &str = include_str!("../tauri.offline-mhc.conf.json");

#[test]
fn clean_dev_builds_the_frontend_and_bundles_no_web_client() {
    let config: Value = serde_json::from_str(TAURI_CONF).expect("parse tauri.conf.json");

    assert_eq!(
        config["build"]["beforeDevCommand"],
        "bun scripts/dev-frontend.mjs",
        "clean dev must use the owned frontend runner before tauri-build validates the frontend"
    );
    assert!(
        config["bundle"]["resources"].get("../ui/dist").is_none(),
        "the gateway serves no web client, so bundles carry no second copy of the frontend"
    );
}

#[test]
fn packages_install_mhc_on_demand_and_only_the_offline_config_bundles_it() {
    let config: Value = serde_json::from_str(TAURI_CONF).expect("parse tauri.conf.json");
    assert!(
        config["bundle"]["resources"]
            .get("resources/mhc/payload")
            .is_none(),
        "default packages ship without mhc; hub setup installs it"
    );
    let before_build = config["build"]["beforeBuildCommand"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !before_build.contains("fetch-mhc"),
        "default builds fetch no mhc: {before_build}"
    );

    let offline: Value =
        serde_json::from_str(OFFLINE_MHC_CONF).expect("parse tauri.offline-mhc.conf.json");
    assert_eq!(
        offline["bundle"]["resources"]["resources/mhc/payload"], "mhc",
        "the hub resolves the bundled mhc from the `mhc` resource dir"
    );
    // The overlay names every default resource too, so the offline package is complete whether
    // the config merge keeps or replaces the resources map.
    for (source, target) in config["bundle"]["resources"]
        .as_object()
        .expect("resources map")
    {
        assert_eq!(&offline["bundle"]["resources"][source], target, "{source}");
    }
    let offline_build = offline["build"]["beforeBuildCommand"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        offline_build,
        format!("bun scripts/fetch-mhc.mjs --from-env --prune && {before_build}"),
        "offline builds fetch and verify the pinned mhc first, then run the default steps"
    );
    // The resource dir must exist in a fresh clone, or tauri-build fails before anything is fetched.
    let payload =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/mhc/payload/.gitkeep");
    assert!(payload.is_file(), "{} must be committed", payload.display());
}
