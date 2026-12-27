use super::*;

#[test]
fn inbound_url_accepts_one_http_or_https_argument() {
    assert_eq!(
        inbound_url_from_args(&["ferryx", "https://example.com/a?b=1"]).as_deref(),
        Some("https://example.com/a?b=1")
    );
    assert_eq!(
        inbound_url_from_args(&["ferryx", "-psn_0_123", "http://example.com"]).as_deref(),
        Some("http://example.com/")
    );
}

#[test]
fn inbound_url_ignores_commands_and_other_schemes() {
    assert_eq!(inbound_url_from_args(&["ferryx"]), None);
    assert_eq!(inbound_url_from_args(&["ferryx", "browser", "list"]), None);
    assert_eq!(
        inbound_url_from_args(&["ferryx", "file:///etc/passwd"]),
        None
    );
    assert_eq!(
        inbound_url_from_args(&["ferryx", "javascript:alert(1)"]),
        None
    );
    assert_eq!(
        inbound_url_from_args(&["ferryx", "https://a.com", "https://b.com"]),
        None
    );
    assert_eq!(
        inbound_url_from_args(&["ferryx", "--daemon", "https://a.com"]),
        None
    );
    assert_eq!(classify_inbound_url("https://"), None);
}

#[test]
fn windows_registration_lists_http_and_https_under_hkcu_capabilities() {
    let values = windows_registry_values(r"C:\Program Files\Ferryx\ferryx.exe");
    let find = |key: &str, name: Option<&str>| {
        values
            .iter()
            .find(|v| v.key == key && v.name.as_deref() == name)
            .map(|v| v.data.as_str())
    };
    let assoc = r"Software\Clients\StartMenuInternet\Ferryx\Capabilities\URLAssociations";
    assert_eq!(find(assoc, Some("http")), Some("FerryxURL"));
    assert_eq!(find(assoc, Some("https")), Some("FerryxURL"));
    assert_eq!(
        find(r"Software\RegisteredApplications", Some("Ferryx")),
        Some(r"Software\Clients\StartMenuInternet\Ferryx\Capabilities")
    );
    assert_eq!(
        find(r"Software\Classes\FerryxURL\shell\open\command", None),
        Some(r#""C:\Program Files\Ferryx\ferryx.exe" "%1""#)
    );
}

#[test]
fn reg_add_args_write_named_and_default_values() {
    let named = RegistryValue {
        key: r"Software\X".into(),
        name: Some("http".into()),
        data: "P".into(),
    };
    assert_eq!(
        windows_reg_add_args(&named),
        [
            "add",
            r"HKCU\Software\X",
            "/v",
            "http",
            "/t",
            "REG_SZ",
            "/d",
            "P",
            "/f"
        ]
    );
    let default = RegistryValue {
        key: r"Software\X".into(),
        name: None,
        data: "".into(),
    };
    assert_eq!(
        windows_reg_add_args(&default),
        [
            "add",
            r"HKCU\Software\X",
            "/ve",
            "/t",
            "REG_SZ",
            "/d",
            "",
            "/f"
        ]
    );
}

#[test]
fn reg_query_output_yields_the_prog_id() {
    let output =
        "\r\nHKEY_CURRENT_USER\\...\\UserChoice\r\n    ProgId    REG_SZ    ChromeHTML\r\n\r\n";
    assert_eq!(
        windows_prog_id_from_reg_query(output).as_deref(),
        Some("ChromeHTML")
    );
    assert_eq!(windows_prog_id_from_reg_query("ERROR: not found"), None);
    assert_eq!(
        windows_status_from_prog_ids(Some("FerryxURL"), Some("ferryxurl")),
        DefaultBrowserStatus::Default
    );
    assert_eq!(
        windows_status_from_prog_ids(Some("FerryxURL"), Some("ChromeHTML")),
        DefaultBrowserStatus::NotDefault {
            current: Some("Google Chrome".into())
        }
    );
}

#[test]
fn linux_desktop_entry_claims_http_and_https_handlers() {
    let entry = linux_desktop_entry("/opt/Ferryx App/ferryx");
    assert!(entry.contains("MimeType=x-scheme-handler/http;x-scheme-handler/https;"));
    assert!(entry.contains("\nExec=\"/opt/Ferryx App/ferryx\" %u\n"));
    let commands = linux_registration_commands();
    assert_eq!(commands[0].0, "xdg-settings");
    assert_eq!(
        commands[0].1,
        ["set", "default-web-browser", LINUX_DESKTOP_FILE]
    );
    assert_eq!(
        linux_status_from_xdg("ferryx-browser.desktop\n"),
        DefaultBrowserStatus::Default
    );
    assert_eq!(
        linux_status_from_xdg("firefox.desktop\n"),
        DefaultBrowserStatus::NotDefault {
            current: Some("Firefox".into())
        }
    );
}

#[test]
fn linux_desktop_entry_quotes_and_escapes_the_exec_path() {
    let exec = |path: &str| {
        linux_desktop_entry(path)
            .lines()
            .find(|line| line.starts_with("Exec="))
            .unwrap()
            .to_string()
    };
    assert_eq!(exec("/opt/a$b/ferryx"), r#"Exec="/opt/a\\$b/ferryx" %u"#);
    assert_eq!(exec("/opt/a`b/ferryx"), r#"Exec="/opt/a\\`b/ferryx" %u"#);
    assert_eq!(exec("/opt/50%/ferryx"), r#"Exec="/opt/50%%/ferryx" %u"#);
    assert_eq!(
        exec(r#"/opt/a\b"c/ferryx"#),
        r#"Exec="/opt/a\\\\b\\"c/ferryx" %u"#
    );
}

#[test]
fn macos_status_needs_both_schemes() {
    assert_eq!(
        macos_status_from_handlers(
            "com.ferryx.app",
            Some("com.Ferryx.App"),
            Some("com.ferryx.app")
        ),
        DefaultBrowserStatus::Default
    );
    assert_eq!(
        macos_status_from_handlers(
            "com.ferryx.app",
            Some("com.ferryx.app"),
            Some("com.apple.safari")
        ),
        DefaultBrowserStatus::NotDefault {
            current: Some("Safari".into())
        }
    );
    assert_eq!(
        macos_status_from_handlers("com.ferryx.app", None, None),
        DefaultBrowserStatus::NotDefault { current: None }
    );
}

#[test]
fn handler_ids_map_to_browser_names_on_every_os() {
    for (id, name) in [
        // Windows ProgIds.
        ("MSEdgeHTM", "Microsoft Edge"),
        ("ChromeHTML", "Google Chrome"),
        ("FirefoxURL-308046B0AF4A39CB", "Firefox"),
        ("BraveHTML", "Brave"),
        ("VivaldiHTM.QWERTY", "Vivaldi"),
        ("OperaStable", "Opera"),
        ("Opera GXStable", "Opera GX"),
        ("ChromiumHTM.ABC", "Chromium"),
        ("IE.HTTP", "Internet Explorer"),
        // macOS bundle ids.
        ("com.apple.Safari", "Safari"),
        ("com.google.Chrome", "Google Chrome"),
        ("com.google.Chrome.canary", "Google Chrome"),
        ("company.thebrowser.Browser", "Arc"),
        ("com.brave.Browser", "Brave"),
        ("org.mozilla.firefox", "Firefox"),
        ("com.microsoft.edgemac", "Microsoft Edge"),
        ("com.operasoftware.Opera", "Opera"),
        ("com.vivaldi.Vivaldi", "Vivaldi"),
        ("org.chromium.Chromium", "Chromium"),
        // Linux desktop file ids.
        ("com.google.Chrome.desktop", "Google Chrome"),
        ("google-chrome.desktop", "Google Chrome"),
        ("firefox_firefox.desktop", "Firefox"),
        ("org.mozilla.firefox.desktop", "Firefox"),
        ("microsoft-edge.desktop", "Microsoft Edge"),
        ("chromium-browser.desktop", "Chromium"),
        ("brave-browser.desktop", "Brave"),
    ] {
        assert_eq!(browser_display_name(id), Some(name), "{id}");
    }
}

#[test]
fn unknown_handlers_never_surface_their_raw_id() {
    for id in [
        "",
        "  ",
        "SomeAppURL",
        "com.example.app",
        "x-www-browser.desktop",
    ] {
        assert_eq!(browser_display_name(id), None, "{id}");
    }
    assert_eq!(
        windows_status_from_prog_ids(Some("SomeAppURL"), None),
        DefaultBrowserStatus::NotDefault { current: None }
    );
    assert_eq!(
        linux_status_from_xdg("custom-launcher.desktop\n"),
        DefaultBrowserStatus::NotDefault { current: None }
    );
}

#[test]
fn inbound_queue_drains_once_and_a_mailto_take_leaves_web_urls_in_order() {
    // One test for both takes: the queue is process-wide, so a second test would race this one.
    for url in [
        "https://one.example/",
        "MAILTO:a@example.com",
        "https://two.example/",
        "mailto:b@example.com",
    ] {
        queue_inbound_url(url.into());
    }
    assert_eq!(
        take_inbound_mailto_urls(),
        ["MAILTO:a@example.com", "mailto:b@example.com"]
    );
    assert!(take_inbound_mailto_urls().is_empty());
    assert_eq!(
        take_inbound_urls(),
        ["https://one.example/", "https://two.example/"]
    );
    assert!(take_inbound_urls().is_empty());
}

#[test]
fn status_serializes_for_the_settings_row() {
    assert_eq!(
        serde_json::to_value(DefaultBrowserStatus::Default).unwrap(),
        serde_json::json!({ "state": "default" })
    );
    assert_eq!(
        serde_json::to_value(DefaultBrowserStatus::NotDefault { current: None }).unwrap(),
        serde_json::json!({ "state": "notDefault", "current": null })
    );
    assert_eq!(
        serde_json::to_value(MakeDefaultOutcome::OpenedSystemSettings).unwrap(),
        serde_json::json!({ "outcome": "openedSystemSettings" })
    );
}

#[test]
fn mailto_urls_are_classified_and_bounded_to_64_kib() {
    let url = "mailto:alice@example.com?subject=Hello&body=World&attach=/etc/passwd";
    assert_eq!(classify_inbound_url(url).as_deref(), Some(url));
    // A cold start and a second instance both receive the link as the only argument.
    assert_eq!(
        inbound_url_from_args(&["ferryx", url]).as_deref(),
        Some(url)
    );

    let prefix = "mailto:a@example.com?body=";
    let largest = format!("{prefix}{}", "a".repeat(MAILTO_MAX_BYTES - prefix.len()));
    assert!(classify_inbound_url(&largest).is_some());
    assert_eq!(classify_inbound_url(&format!("{largest}a")), None);
    assert_eq!(classify_inbound_url("file:///etc/passwd"), None);
}

#[test]
fn mailto_registration_artifacts_cover_all_three_desktops() {
    let plist = include_str!("../../../../../src-tauri/Info.plist");
    assert!(plist.contains("<string>mailto</string>"));
    assert!(plist.contains("<string>http</string>"));
    assert!(plist.contains("<string>https</string>"));

    let appx = include_str!("../../../../../src-tauri/windows/msix/AppxManifest.xml");
    assert!(appx.contains(r#"<uap3:Protocol Name="mailto" Parameters='"%1"'>"#));

    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../../../src-tauri/tauri.conf.json"))
            .expect("tauri.conf.json");
    let bundle = &config["bundle"];
    assert_eq!(
        bundle["windows"]["nsis"]["installerHooks"],
        "windows/installer/mail-hooks.nsh"
    );
    assert_eq!(
        bundle["windows"]["wix"]["fragmentPaths"][0],
        "windows/installer/mail.wxs"
    );
    assert_eq!(
        bundle["windows"]["wix"]["componentRefs"][0],
        "FerryxMailRegistration"
    );
    for format in ["deb", "rpm"] {
        assert_eq!(
            bundle["linux"][format]["desktopTemplate"],
            "packaging/linux/ferryx.desktop"
        );
    }

    let installers = [
        include_str!("../../../../../src-tauri/windows/installer/mail-hooks.nsh"),
        include_str!("../../../../../src-tauri/windows/installer/mail.wxs"),
    ];
    for value in windows_mail_registry_values("ferryx.exe") {
        for installer in installers {
            assert!(installer.contains(&value.key), "missing {}", value.key);
        }
    }

    let package_entry = include_str!("../../../../../src-tauri/packaging/linux/ferryx.desktop");
    assert!(package_entry.contains("Exec={{exec}} %u"));
    assert!(package_entry.contains("MimeType=x-scheme-handler/mailto;"));
    let user_entry = linux_mail_desktop_entry("/opt/My Apps/ferryx");
    assert!(user_entry.contains("Exec=\"/opt/My Apps/ferryx\" %u"));
    assert!(user_entry.contains("MimeType=x-scheme-handler/mailto;"));
}

#[test]
fn mail_default_status_recognizes_every_ferryx_registration() {
    for own in ["ferryx-mail.desktop\n", "Ferryx.desktop\n"] {
        assert_eq!(
            linux_mail_status_from_xdg(own),
            DefaultBrowserStatus::Default
        );
    }
    assert_eq!(
        linux_mail_status_from_xdg(""),
        DefaultBrowserStatus::NotDefault { current: None }
    );
    assert_eq!(
        windows_mail_status_from_choice(Some("Ferryx.mailto"), None),
        DefaultBrowserStatus::Default
    );
    assert_eq!(
        windows_mail_status_from_choice(
            Some("AppXabc"),
            Some("AppUserModelID REG_SZ ProjectMaho.Ferryx_x1!Ferryx")
        ),
        DefaultBrowserStatus::Default
    );
    assert_eq!(
        windows_mail_status_from_choice(Some("AppXabc"), None),
        DefaultBrowserStatus::NotDefault { current: None }
    );
    assert!(windows_is_packaged_exe(
        r"C:\Program Files\WindowsApps\ProjectMaho.Ferryx_1\ferryx.exe"
    ));
    assert!(!windows_is_packaged_exe(
        r"C:\Users\a\AppData\Local\Ferryx\ferryx.exe"
    ));
}
