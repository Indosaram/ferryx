use serde_json::Value;

const TAURI_CONF: &str = include_str!("../tauri.conf.json");
const TAURI_MACOS_CONF: &str = include_str!("../tauri.macos.conf.json");
const DEV_RUNNER: &str = include_str!("../../scripts/macos-dev-runner.sh");
const INFO_PLIST: &str = include_str!("../Info.plist");

/// The plist text with all whitespace removed, so a key and its value match across line breaks.
fn compact(plist: &str) -> String {
    plist.split_whitespace().collect()
}

#[test]
fn built_in_browser_may_load_plain_http_pages() {
    // WKWebView applies App Transport Security: without this exception every http:// page fails
    // with NSURLErrorDomain -1022 (load error `ats`) and dns/refused/timeout are never reached.
    let allow = "<key>NSAppTransportSecurity</key><dict><key>NSAllowsArbitraryLoadsInWebContent</key><true/></dict>";
    assert!(
        compact(INFO_PLIST).contains(allow),
        "the bundle Info.plist must allow plain-http web content"
    );
    assert!(
        compact(DEV_RUNNER).contains(allow),
        "the dev bundle plist must match the release one"
    );
    assert!(
        !compact(INFO_PLIST).contains("<key>NSAllowsArbitraryLoads</key>"),
        "only web content is exempt; the app's own networking keeps ATS"
    );
}

#[test]
fn base_tauri_config_omits_platform_specific_runner() {
    let config: Value = serde_json::from_str(TAURI_CONF).expect("parse tauri.conf.json");

    assert!(
        config["build"].get("runner").is_none(),
        "the base config must not run a macOS shell script on Windows or Linux"
    );
}

#[test]
fn development_runner_launches_named_macos_app_bundle() {
    let macos_config: Value =
        serde_json::from_str(TAURI_MACOS_CONF).expect("parse tauri.macos.conf.json");

    assert_eq!(
        macos_config["build"]["runner"],
        "../scripts/macos-dev-runner.sh"
    );
    assert!(
        DEV_RUNNER.contains("APP_DIR=\"$TARGET_DIR/Ferryx.app\""),
        "the development runner must create a Ferryx.app bundle for the Dock"
    );
    assert!(
        DEV_RUNNER.contains("install_atomic \"$TARGET_DIR/ferryx\" \"$MACOS_DIR/ferryx\""),
        "the development runner must place the binary inside Ferryx.app"
    );
    assert!(
        !DEV_RUNNER.contains("cp -f \"$TARGET_DIR/ferryx\" \"$MACOS_DIR/ferryx\""),
        "the binary must not be rewritten in place: mutating a running executable's pages makes the \
         kernel invalidate its code signature and SIGKILL the running app"
    );
    assert!(
        DEV_RUNNER.contains("mv -f \"$tmp\" \"$dest\""),
        "install_atomic must publish through a rename so a running Ferryx keeps its inode"
    );
    assert!(
        DEV_RUNNER.contains("exec \"$MACOS_DIR/ferryx\""),
        "the development runner must launch from the named app bundle"
    );
}

#[test]
fn development_runner_synthesizes_missing_dev_info_plist() {
    assert!(
        DEV_RUNNER.contains("DEV_PLIST=\"$TARGET_DIR/Contents/Info.plist\""),
        "a clean or rebuilt target/ has no Contents/Info.plist: the runner must locate it"
    );
    assert!(
        DEV_RUNNER.contains("cat > \"$DEV_PLIST\""),
        "when the plist is absent the runner must synthesize a minimal dev one instead of failing cp"
    );
}

#[test]
fn development_runner_rewrites_dev_plist_missing_the_ats_exception() {
    // A target/ assembled before the ATS exception keeps its old plist unless the runner rewrites
    // it; dev then fails every plain-http page with `ats`. The runner looks for a key added after
    // the exception, so a plist that old lacks it too.
    assert!(
        DEV_RUNNER.contains(
            "if [[ ! -f \"$DEV_PLIST\" ]] || ! grep -q '<key>NSCalendarsFullAccessUsageDescription</key>' \"$DEV_PLIST\"; then"
        ),
        "an existing dev plist from before the ATS exception must be regenerated"
    );
    let synthesized = DEV_RUNNER
        .split_once("cat > \"$DEV_PLIST\" <<'PLIST'\n")
        .and_then(|(_, rest)| rest.split_once("\nPLIST\n"))
        .map(|(plist, _)| plist)
        .expect("the runner writes the dev plist from a heredoc");
    assert!(
        synthesized.contains("<key>NSCalendarsFullAccessUsageDescription</key>"),
        "the rewritten plist must hold the key the runner looks for"
    );
    assert!(
        synthesized.contains(
            "<key>NSAppTransportSecurity</key><dict><key>NSAllowsArbitraryLoadsInWebContent</key><true/></dict>"
        ),
        "the rewritten plist must carry the ATS exception"
    );
}
