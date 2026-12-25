const LIB_SOURCE: &str = include_str!("../src/lib.rs");
const FRONTEND_BRIDGE: &str = include_str!("../../ui/src/lib/tauri.ts");
const APP_SOURCE: &str = include_str!("../../ui/src/App.tsx");

const DEAD_MENU_ITEM_IDS: [&str; 2] = ["sidebar.left.toggle", "commandPalette.open"];
const NATIVE_SHORTCUT_EVENTS: [(&str, &str); 2] = [
    ("menu_toggle_sidebar", "onToggleSidebarMenu"),
    ("menu_command_palette", "onCommandPaletteMenu"),
];
const LIVE_MENU_EVENTS: [&str; 2] = ["menu_new_terminal_tab", "menu_close_tab"];

// Linux gets no menu bar (GTK would pack it above the webview); macOS and Windows do.
#[test]
fn app_menu_is_compiled_for_desktop_platforms_except_linux() {
    let definition =
        "#[cfg(all(feature = \"desktop\", not(target_os = \"linux\")))]\nfn install_app_menu<R:";
    assert!(LIB_SOURCE.contains(definition));

    let installation = LIB_SOURCE
        .find("install_app_menu(app.handle(), &[])")
        .expect("setup installs the app menu");
    let (_, guard) = LIB_SOURCE[..installation]
        .rsplit_once("#[cfg(")
        .expect("the installation is platform gated");
    assert!(guard.starts_with("not(target_os = \"linux\"))]"));
}

#[test]
fn app_menu_builds_its_own_root_instead_of_extending_the_default_menu() {
    assert!(
        !LIB_SOURCE.contains("Menu::default("),
        "Menu::default already provides App/Edit/Window submenus, so appending our own \
         duplicates Edit and Window in the menu bar"
    );
}

#[test]
fn app_menu_never_claims_an_accelerator_without_a_frontend_listener() {
    for id in DEAD_MENU_ITEM_IDS {
        assert!(
            !LIB_SOURCE.contains(id),
            "menu item {id} owns its accelerator on macOS, which stops the webview from \
             ever receiving the keydown that ui/src/lib/shortcuts.ts binds"
        );
    }
    for (event, handler) in NATIVE_SHORTCUT_EVENTS {
        assert!(
            LIB_SOURCE.contains(event) && FRONTEND_BRIDGE.contains(event),
            "{event} must be forwarded to its frontend listener"
        );
        assert!(
            APP_SOURCE.contains(&format!("void {handler}(")),
            "{event} must have an active App handler"
        );
    }
    for event in LIVE_MENU_EVENTS {
        assert!(
            LIB_SOURCE.contains(event),
            "{event} is consumed by ui/src/App.tsx and must keep its menu item"
        );
    }
}
