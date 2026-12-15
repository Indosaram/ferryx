use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MenuSectionSpec {
    pub label: String,
    pub items: Vec<MenuItemSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MenuItemSpec {
    pub id: String,
    pub label: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default)]
    pub shortcut: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

const fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuPlatform {
    Macos,
    Windows,
    Linux,
}

pub fn menu_accelerator(
    sections: &[MenuSectionSpec],
    action_id: &str,
    platform: MenuPlatform,
) -> Option<String> {
    let item = sections
        .iter()
        .flat_map(|section| &section.items)
        .find(|item| item.id == action_id)?;
    let shortcut = item.shortcut.as_deref()?;
    if shortcut.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in shortcut.split('+') {
        let resolved = match part {
            "Mod" | "CmdOrCtrl" | "CommandOrControl" => match platform {
                MenuPlatform::Macos => "Super",
                MenuPlatform::Windows | MenuPlatform::Linux => "Ctrl",
            },
            "Cmd" | "Command" => "Super",
            "Control" => "Ctrl",
            "Option" => "Alt",
            "" => return None,
            other => other,
        };
        if !parts.contains(&resolved) {
            parts.push(resolved);
        }
    }
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_resolves_the_platform_modifier() {
        // Given: a disabled command still exposes its configured accelerator.
        let sections: Vec<MenuSectionSpec> = serde_json::from_str(
            r#"[{"label":"File","items":[{"id":"tab.close","label":"Close","enabled":false,"shortcut":"CmdOrCtrl+Shift+W"}]}]"#,
        ).expect("valid menu fixture");
        // When / Then: all three platforms resolve the same registry command deterministically.
        for (platform, expected) in [
            (MenuPlatform::Macos, "Super+Shift+W"),
            (MenuPlatform::Windows, "Ctrl+Shift+W"),
            (MenuPlatform::Linux, "Ctrl+Shift+W"),
        ] {
            assert_eq!(
                menu_accelerator(&sections, "tab.close", platform).as_deref(),
                Some(expected)
            );
        }
        assert!(!sections[0].items[0].enabled);
    }

    #[test]
    fn accelerator_is_absent_when_command_is_unbound_or_missing() {
        // Given: an unbound command sent by the registry.
        let sections: Vec<MenuSectionSpec> = serde_json::from_str(
            r#"[{"label":"File","items":[{"id":"tab.close","label":"Close"}]}]"#,
        )
        .expect("valid unbound fixture");
        // When / Then: no platform invents an accelerator.
        for platform in [
            MenuPlatform::Macos,
            MenuPlatform::Windows,
            MenuPlatform::Linux,
        ] {
            assert_eq!(menu_accelerator(&sections, "tab.close", platform), None);
            assert_eq!(menu_accelerator(&sections, "missing", platform), None);
        }
    }
}
