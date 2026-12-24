use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::menu::{
    CheckMenuItemBuilder, ContextMenu, IconMenuItemBuilder, Menu, MenuItemBuilder, MenuItemKind,
    NativeIcon, PredefinedMenuItem, SubmenuBuilder,
};
use tauri::{AppHandle, Emitter, LogicalPosition, Manager, Position, Runtime, Window};

use crate::ipc::{IpcError, IpcErrorCode};

pub const MENU_ACTION_EVENT: &str = "ferryx://menu-action";

const MAX_POPUP_MENU_ITEMS: usize = 256;
const MAX_POPUP_OWNERS_CAPACITY: usize = 2048;

/// Maps active popup menu item IDs back to `(generation, window_label)` so clicks on unfocused
/// windows or mail popout windows route to their originating window without cross-popup clobbering.
static POPUP_ITEM_OWNERS: OnceLock<Mutex<HashMap<String, (u64, String)>>> = OnceLock::new();
static NEXT_POPUP_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Serializes modal `popup_at` calls so Windows/GTK cannot re-enter nested modal loops.
static POPUP_MODAL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn popup_item_owners() -> &'static Mutex<HashMap<String, (u64, String)>> {
    POPUP_ITEM_OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn popup_modal_lock() -> &'static tokio::sync::Mutex<()> {
    POPUP_MODAL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn validate_and_collect_item_ids(
    entries: &[NativeMenuEntry],
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), IpcError> {
    for entry in entries {
        match entry {
            NativeMenuEntry::Item(spec) => {
                if out.len() >= MAX_POPUP_MENU_ITEMS {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        format!("Popup menu exceeds maximum of {MAX_POPUP_MENU_ITEMS} items"),
                    ));
                }
                out.push(spec.id.clone());
            }
            NativeMenuEntry::Separator => {}
            NativeMenuEntry::Submenu { items, .. } => {
                if depth >= 1 {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "Nested submenus are not supported",
                    ));
                }
                validate_and_collect_item_ids(items, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

fn register_popup_owners(
    entries: &[NativeMenuEntry],
    window_label: &str,
) -> Result<(u64, Vec<String>), IpcError> {
    let mut ids = Vec::new();
    validate_and_collect_item_ids(entries, 0, &mut ids)?;
    let generation = NEXT_POPUP_GENERATION.fetch_add(1, Ordering::Relaxed);
    if ids.is_empty() {
        return Ok((generation, ids));
    }
    let mut owners = popup_item_owners().lock();
    // Evict only the oldest generations if capacity is exceeded so currently active popups survive.
    while owners.len() + ids.len() > MAX_POPUP_OWNERS_CAPACITY {
        let Some(oldest_gen) = owners.values().map(|(g, _)| *g).min() else {
            break;
        };
        owners.retain(|_, (g, _)| *g != oldest_gen);
    }
    for id in &ids {
        owners.insert(id.clone(), (generation, window_label.to_string()));
    }
    Ok((generation, ids))
}

fn take_popup_owner(id: &str) -> Option<String> {
    popup_item_owners()
        .lock()
        .remove(id)
        .map(|(_, label)| label)
}

fn remove_popup_owners(generation: u64, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut owners = popup_item_owners().lock();
    for id in ids {
        if owners.get(id).is_some_and(|(g, _)| *g == generation) {
            owners.remove(id);
        }
    }
}

/// Escapes literal `&` to `&&` so `muda` preserves `&` on macOS/Windows/Linux instead of stripping
/// it or converting it into an underlined keyboard mnemonic.
fn escape_muda_mnemonic(label: &str) -> String {
    label.replace('&', "&&")
}

/// Normalizes UI shortcut display labels (including macOS Unicode glyphs such as `⌘⇧D`) into
/// `muda` accelerator syntax (`Cmd+Shift+D`) so native menus display accelerators consistently.
fn normalize_muda_accelerator(shortcut: &str) -> Option<String> {
    let trimmed = shortcut.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains(['⌘', '⇧', '⌥', '⌃']) {
        let mut parts: Vec<&str> = Vec::new();
        let mut rest = String::new();
        let chars: Vec<char> = trimmed.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            match ch {
                '⌃' => parts.push("Ctrl"),
                '⌥' => parts.push("Alt"),
                '⇧' => parts.push("Shift"),
                '⌘' => parts.push("Cmd"),
                ' ' => {}
                // Preserve a trailing literal `+` (e.g. `⌘+` / `⌘⇧+`) instead of dropping it as a separator.
                '+' if idx + 1 < chars.len() => {}
                '+' => rest.push('+'),
                other => rest.push(other),
            }
        }
        let key = match rest.as_str() {
            "←" => "Left".to_string(),
            "→" => "Right".to_string(),
            "↑" => "Up".to_string(),
            "↓" => "Down".to_string(),
            "↵" | "⏎" => "Enter".to_string(),
            "⌫" => "Backspace".to_string(),
            "⌦" => "Delete".to_string(),
            "⇥" => "Tab".to_string(),
            "⎋" => "Escape".to_string(),
            "+" => "Plus".to_string(),
            "" => return None,
            other => other.to_string(),
        };
        parts.push(&key);
        return Some(parts.join("+"));
    }
    Some(trimmed.to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeMenuActionPayload {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeMenuPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeMenuItemSpec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub shortcut: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeMenuEntry {
    Item(NativeMenuItemSpec),
    Separator,
    Submenu {
        label: String,
        items: Vec<NativeMenuEntry>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativePopupMenuRequest {
    pub items: Vec<NativeMenuEntry>,
    pub position: NativeMenuPoint,
}

fn resolve_native_icon(icon: &str) -> Option<NativeIcon> {
    match icon {
        "add" => Some(NativeIcon::Add),
        "bookmarks" => Some(NativeIcon::Bookmarks),
        "close" | "stop" => Some(NativeIcon::StopProgress),
        "computer" | "desktop" => Some(NativeIcon::Computer),
        "disk" => Some(NativeIcon::FolderSmart),
        "external" | "link" => Some(NativeIcon::FollowLinkFreestanding),
        "folder" => Some(NativeIcon::Folder),
        "history" => Some(NativeIcon::ListView),
        "info" => Some(NativeIcon::Info),
        "lock" => Some(NativeIcon::LockLocked),
        "network" => Some(NativeIcon::Network),
        "refresh" => Some(NativeIcon::Refresh),
        "remove" => Some(NativeIcon::Remove),
        "reveal" => Some(NativeIcon::RevealFreestanding),
        "settings" => Some(NativeIcon::PreferencesGeneral),
        "share" => Some(NativeIcon::Share),
        "trash" => Some(NativeIcon::TrashFull),
        "user" => Some(NativeIcon::User),
        _ => None,
    }
}

fn resolve_agent_icon(agent: &str) -> Option<&'static [u8]> {
    match agent.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(include_bytes!(
            "../../resources/agent-menu-icons/claude.png"
        )),
        "codex" => Some(include_bytes!("../../resources/agent-menu-icons/codex.png")),
        "antigravity" | "agy" | "antigravity-cli" => Some(include_bytes!(
            "../../resources/agent-menu-icons/antigravity.png"
        )),
        "opencode" => Some(include_bytes!(
            "../../resources/agent-menu-icons/opencode.png"
        )),
        "omo" | "maho" => Some(include_bytes!("../../resources/agent-menu-icons/omo.png")),
        "cursor" | "cursor-agent" => Some(include_bytes!(
            "../../resources/agent-menu-icons/cursor.png"
        )),
        "aider" => Some(include_bytes!("../../resources/agent-menu-icons/aider.png")),
        "crush" => Some(include_bytes!("../../resources/agent-menu-icons/crush.png")),
        "droid" => Some(include_bytes!("../../resources/agent-menu-icons/droid.png")),
        "copilot" => Some(include_bytes!(
            "../../resources/agent-menu-icons/copilot.png"
        )),
        "grok" => Some(include_bytes!("../../resources/agent-menu-icons/grok.png")),
        "kimi" => Some(include_bytes!("../../resources/agent-menu-icons/kimi.png")),
        "cline" => Some(include_bytes!("../../resources/agent-menu-icons/cline.png")),
        "pi" | "omp" => Some(include_bytes!("../../resources/agent-menu-icons/pi.png")),
        "gjc" => Some(include_bytes!("../../resources/agent-menu-icons/gjc.png")),
        _ => None,
    }
}

fn resolve_ui_menu_icon(icon: &str) -> Option<&'static [u8]> {
    match icon.trim().to_ascii_lowercase().as_str() {
        "terminal" => Some(include_bytes!("../../resources/menu-icons/terminal.png")),
        "chat" => Some(include_bytes!("../../resources/menu-icons/chat.png")),
        "browser" => Some(include_bytes!("../../resources/menu-icons/browser.png")),
        "browser-private" => Some(include_bytes!(
            "../../resources/menu-icons/browser-private.png"
        )),
        "menu-settings" => Some(include_bytes!("../../resources/menu-icons/settings.png")),
        _ => None,
    }
}

fn custom_icon_cache() -> &'static parking_lot::Mutex<HashMap<usize, (Vec<u8>, u32, u32)>> {
    static CACHE: OnceLock<parking_lot::Mutex<HashMap<usize, (Vec<u8>, u32, u32)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn resolve_custom_icon(icon: &str) -> tauri::Result<Option<tauri::image::Image<'static>>> {
    let bytes = if let Some(agent) = icon.strip_prefix("agent:") {
        resolve_agent_icon(agent)
    } else {
        resolve_ui_menu_icon(icon).or_else(|| resolve_agent_icon(icon))
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let cache_key = bytes.as_ptr() as usize;
    if let Some((rgba, width, height)) = custom_icon_cache().lock().get(&cache_key).cloned() {
        return Ok(Some(tauri::image::Image::new_owned(rgba, width, height)));
    }
    let decoded = tauri::image::Image::from_bytes(bytes)?;
    let rgba = decoded.rgba().to_vec();
    let width = decoded.width();
    let height = decoded.height();
    custom_icon_cache()
        .lock()
        .insert(cache_key, (rgba.clone(), width, height));
    Ok(Some(tauri::image::Image::new_owned(rgba, width, height)))
}

fn build_item_kind<R: Runtime, M: Manager<R>>(
    manager: &M,
    spec: &NativeMenuItemSpec,
) -> tauri::Result<MenuItemKind<R>> {
    let enabled = spec.enabled.unwrap_or(true);
    let label = escape_muda_mnemonic(&spec.label);
    let accel = spec
        .shortcut
        .as_deref()
        .and_then(normalize_muda_accelerator);
    if let Some(checked) = spec.checked {
        let mut item = CheckMenuItemBuilder::with_id(spec.id.clone(), label)
            .checked(checked)
            .enabled(enabled);
        if let Some(shortcut) = &accel {
            item = item.accelerator(shortcut.as_str());
        }
        return Ok(MenuItemKind::Check(item.build(manager)?));
    }
    let icon_name = spec.icon.as_deref().unwrap_or("");
    if let Some(icon) = resolve_native_icon(icon_name) {
        let mut item = IconMenuItemBuilder::with_id(spec.id.clone(), label)
            .enabled(enabled)
            .native_icon(icon);
        if let Some(shortcut) = &accel {
            item = item.accelerator(shortcut.as_str());
        }
        Ok(MenuItemKind::Icon(item.build(manager)?))
    } else {
        // Upstream muda 0.19.3 allocates a Win32 CreateDIBSection HBITMAP per IconMenuItem
        // without calling DeleteObject on Menu::drop, leaking 15-30+ GDI handles per popup open
        // on Windows. Skip custom bitmap icons on Windows until upstream frees hbmpItem.
        #[cfg(not(windows))]
        if let Some(icon) = resolve_custom_icon(icon_name)? {
            let mut item = IconMenuItemBuilder::with_id(spec.id.clone(), label)
                .enabled(enabled)
                .icon(icon);
            if let Some(shortcut) = &accel {
                item = item.accelerator(shortcut.as_str());
            }
            return Ok(MenuItemKind::Icon(item.build(manager)?));
        }
        let mut item = MenuItemBuilder::with_id(spec.id.clone(), label).enabled(enabled);
        if let Some(shortcut) = &accel {
            item = item.accelerator(shortcut.as_str());
        }
        Ok(MenuItemKind::MenuItem(item.build(manager)?))
    }
}

fn add_entries<R: Runtime, M: Manager<R>>(
    manager: &M,
    entries: &[NativeMenuEntry],
) -> tauri::Result<Menu<R>> {
    let mut menu_items: Vec<MenuItemKind<R>> = Vec::new();
    for entry in entries {
        match entry {
            NativeMenuEntry::Item(spec) => {
                menu_items.push(build_item_kind(manager, spec)?);
            }
            NativeMenuEntry::Separator => {
                menu_items.push(MenuItemKind::Predefined(PredefinedMenuItem::separator(
                    manager,
                )?));
            }
            NativeMenuEntry::Submenu { label, items } => {
                let mut sub = SubmenuBuilder::new(manager, escape_muda_mnemonic(label));
                for child in items {
                    sub = match child {
                        NativeMenuEntry::Item(spec) => {
                            let item = build_item_kind(manager, spec)?;
                            sub.item(&item)
                        }
                        NativeMenuEntry::Separator => {
                            sub.item(&PredefinedMenuItem::separator(manager)?)
                        }
                        NativeMenuEntry::Submenu { .. } => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "nested submenus are not supported",
                            )
                            .into());
                        }
                    };
                }
                menu_items.push(MenuItemKind::Submenu(sub.build()?));
            }
        }
    }
    let menu = Menu::new(manager)?;
    let item_refs: Vec<&dyn tauri::menu::IsMenuItem<R>> = menu_items
        .iter()
        .map(|item| item as &dyn tauri::menu::IsMenuItem<R>)
        .collect();
    menu.append_items(&item_refs)?;
    Ok(menu)
}

async fn popup_native_menu<R: Runtime>(
    window: &Window<R>,
    request: NativePopupMenuRequest,
) -> Result<(), IpcError> {
    if !request.position.x.is_finite() || !request.position.y.is_finite() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "Popup menu position coordinates must be finite",
        ));
    }
    // Fail fast if another native OS popup is already modal instead of queueing behind it:
    // queued calls aborted on the frontend would otherwise pop a dead zombie menu afterward.
    let Ok(_modal_guard) = popup_modal_lock().try_lock() else {
        return Ok(());
    };
    // Route directly to the invoking window so right-clicking an unfocused window or a mail popout
    // window pops up at the right place and routes its action back to that exact window.
    let (generation, registered_ids) = register_popup_owners(&request.items, window.label())?;
    let window_clone = window.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dispatch = window
        .run_on_main_thread(move || {
            let result = add_entries(&window_clone, &request.items)
                .and_then(|menu| {
                    let logical = LogicalPosition::new(request.position.x, request.position.y);
                    menu.popup_at(window_clone, Position::Logical(logical))
                })
                .map_err(|e| e.to_string());
            let _ = sender.send(result);
        })
        .map_err(|e| IpcError::internal(format!("Could not dispatch popup menu: {e}")));
    if let Err(err) = dispatch {
        remove_popup_owners(generation, &registered_ids);
        return Err(err);
    }
    let outcome = receiver
        .await
        .map_err(|_| IpcError::internal("Popup menu task was cancelled"))
        .and_then(|res| res.map_err(IpcError::internal));
    if outcome.is_err() {
        remove_popup_owners(generation, &registered_ids);
    } else if !registered_ids.is_empty() {
        // Keep ownership entries briefly after popup_at returns so a queued menu click event still
        // resolves its window label, then reap any unclicked/dismissed IDs for this generation.
        ferryx_foundation::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            remove_popup_owners(generation, &registered_ids);
        });
    }
    outcome
}

#[tauri::command]
pub async fn cmd_native_popup_menu<R: Runtime>(
    window: Window<R>,
    items: Vec<NativeMenuEntry>,
    position: NativeMenuPoint,
) -> Result<(), IpcError> {
    popup_native_menu(&window, NativePopupMenuRequest { items, position }).await
}

#[tauri::command]
pub async fn cmd_native_terminal_context_menu<R: Runtime>(
    window: Window<R>,
    items: Vec<NativeMenuEntry>,
    position: NativeMenuPoint,
) -> Result<(), IpcError> {
    popup_native_menu(&window, NativePopupMenuRequest { items, position }).await
}

#[tauri::command]
pub async fn cmd_native_tab_context_menu<R: Runtime>(
    window: Window<R>,
    items: Vec<NativeMenuEntry>,
    position: NativeMenuPoint,
) -> Result<(), IpcError> {
    popup_native_menu(&window, NativePopupMenuRequest { items, position }).await
}

#[tauri::command]
pub async fn cmd_native_new_tab_menu<R: Runtime>(
    window: Window<R>,
    items: Vec<NativeMenuEntry>,
    position: NativeMenuPoint,
) -> Result<(), IpcError> {
    popup_native_menu(&window, NativePopupMenuRequest { items, position }).await
}

#[tauri::command]
pub async fn cmd_native_sidebar_context_menu<R: Runtime>(
    window: Window<R>,
    items: Vec<NativeMenuEntry>,
    position: NativeMenuPoint,
) -> Result<(), IpcError> {
    popup_native_menu(&window, NativePopupMenuRequest { items, position }).await
}

pub fn register_menu_event_forwarder<R: Runtime>(app: &AppHandle<R>) {
    app.on_menu_event(move |app_handle, event| {
        let id = event.id().0.clone();
        let payload = NativeMenuActionPayload { id: id.clone() };
        // Prefer the exact window that opened this popup; fall back to focused_window for app menu
        // bar actions that have no per-popup owner entry.
        let delivered = if let Some(owner_label) = take_popup_owner(&id) {
            app_handle.emit_to(owner_label, MENU_ACTION_EVENT, payload)
        } else {
            match crate::window_registry::focused_window(app_handle) {
                Some(window) => app_handle.emit_to(window.label(), MENU_ACTION_EVENT, payload),
                None => app_handle.emit(MENU_ACTION_EVENT, payload),
            }
        };
        if let Err(error) = delivered {
            // The popup request already returned, so a lost selection has no other trace: the
            // chosen entry silently does nothing without this line.
            tracing::warn!(%error, "[native_menu] failed to forward menu action");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_native_icon_maps_only_supported_names() {
        assert_eq!(resolve_native_icon("add"), Some(NativeIcon::Add));
        assert_eq!(resolve_native_icon("trash"), Some(NativeIcon::TrashFull));
        assert_eq!(resolve_native_icon("disk"), Some(NativeIcon::FolderSmart));
        assert_eq!(resolve_native_icon("history"), Some(NativeIcon::ListView));
        assert_eq!(
            resolve_native_icon("external"),
            Some(NativeIcon::FollowLinkFreestanding)
        );
        assert_eq!(resolve_native_icon("unknown"), None);
        assert_eq!(resolve_native_icon(""), None);
    }

    #[test]
    fn resolve_agent_icons_and_decode_custom_icon() {
        for agent in [
            "claude",
            "codex",
            "antigravity",
            "agy",
            "antigravity-cli",
            "opencode",
            "omo",
            "maho",
            "cursor",
            "cursor-agent",
            "aider",
            "crush",
            "droid",
            "copilot",
            "grok",
            "kimi",
            "cline",
            "pi",
            "omp",
            "gjc",
        ] {
            assert!(
                resolve_agent_icon(agent).is_some(),
                "missing icon for {agent}"
            );
        }
        assert!(resolve_agent_icon("unknown").is_none());

        let image = resolve_custom_icon("agent:claude")
            .expect("icon decodes")
            .expect("Claude icon resolves");
        assert_eq!(image.width(), 36);
        assert_eq!(image.height(), 36);

        let maho = resolve_custom_icon("agent:maho")
            .expect("maho icon decodes")
            .expect("Maho icon resolves");
        assert_eq!(maho.width(), 36);
        assert_eq!(maho.height(), 36);

        for ui_icon in [
            "terminal",
            "chat",
            "browser",
            "browser-private",
            "menu-settings",
        ] {
            let decoded = resolve_custom_icon(ui_icon)
                .expect("ui menu icon decodes")
                .unwrap_or_else(|| panic!("missing ui menu icon for {ui_icon}"));
            assert_eq!(decoded.width(), 36);
            assert_eq!(decoded.height(), 36);
        }
        // `agent:` namespace must not resolve UI menu icons.
        assert!(resolve_custom_icon("agent:terminal").expect("ok").is_none());
        assert!(resolve_custom_icon("agent:browser").expect("ok").is_none());
    }

    #[test]
    fn item_spec_deserializes_with_defaults_and_checked() {
        let spec: NativeMenuItemSpec = serde_json::from_str(
            r#"{"id":"copy","label":"Copy","shortcut":"CmdOrCtrl+C","checked":true}"#,
        )
        .expect("spec parses");
        assert_eq!(spec.id, "copy");
        assert!(spec.enabled.is_none());
        assert_eq!(spec.checked, Some(true));
        assert!(spec.icon.is_none());
        assert_eq!(spec.shortcut.as_deref(), Some("CmdOrCtrl+C"));
    }

    #[test]
    fn entries_deserialize_separator_and_submenu() {
        let entries: Vec<NativeMenuEntry> = serde_json::from_str(
            r#"[
                {"kind":"item","id":"a","label":"A"},
                {"kind":"separator"},
                {"kind":"submenu","label":"Sub","items":[{"kind":"item","id":"b","label":"B","icon":"agent:claude","shortcut":"CmdOrCtrl+N"}]}
            ]"#,
        )
        .expect("entries parse");
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn popup_owner_tracks_top_level_and_submenu_ids_and_cleans_up() {
        let entries = vec![
            NativeMenuEntry::Item(NativeMenuItemSpec {
                id: "popup-test:0".into(),
                label: "Copy".into(),
                enabled: None,
                checked: None,
                icon: None,
                shortcut: None,
            }),
            NativeMenuEntry::Submenu {
                label: "More".into(),
                items: vec![NativeMenuEntry::Item(NativeMenuItemSpec {
                    id: "popup-test:1".into(),
                    label: "Claude".into(),
                    enabled: None,
                    checked: Some(true),
                    icon: Some("agent:claude".into()),
                    shortcut: None,
                })],
            },
        ];
        let (gen1, ids) = register_popup_owners(&entries, "mail-popout-1").expect("register");
        assert_eq!(ids, vec!["popup-test:0", "popup-test:1"]);
        assert_eq!(
            take_popup_owner("popup-test:1").as_deref(),
            Some("mail-popout-1")
        );
        assert_eq!(take_popup_owner("popup-test:1"), None);
        // Re-registering the same ID under a newer generation must not be clobbered by stale gen1 cleanup.
        let (gen2, ids2) = register_popup_owners(&entries, "ws-2").expect("re-register");
        remove_popup_owners(gen1, &ids);
        assert_eq!(take_popup_owner("popup-test:0").as_deref(), Some("ws-2"));
        remove_popup_owners(gen2, &ids2);
        assert_eq!(take_popup_owner("popup-test:1"), None);
    }

    #[test]
    fn muda_mnemonic_and_accelerator_helpers_normalize_display_strings() {
        assert_eq!(escape_muda_mnemonic("Find & Replace"), "Find && Replace");
        assert_eq!(escape_muda_mnemonic("Copy"), "Copy");
        assert_eq!(normalize_muda_accelerator("⌘F").as_deref(), Some("Cmd+F"));
        assert_eq!(
            normalize_muda_accelerator("⌘⇧D").as_deref(),
            Some("Cmd+Shift+D")
        );
        assert_eq!(
            normalize_muda_accelerator("Ctrl+Shift+C").as_deref(),
            Some("Ctrl+Shift+C")
        );
        assert_eq!(
            normalize_muda_accelerator("⌘+").as_deref(),
            Some("Cmd+Plus")
        );
        assert_eq!(
            normalize_muda_accelerator("⌘⇧+").as_deref(),
            Some("Cmd+Shift+Plus")
        );
        assert_eq!(normalize_muda_accelerator("   "), None);
    }

    #[test]
    fn register_popup_owners_rejects_nested_submenus_and_oversized_menus() {
        let nested = vec![NativeMenuEntry::Submenu {
            label: "Outer".into(),
            items: vec![NativeMenuEntry::Submenu {
                label: "Inner".into(),
                items: vec![],
            }],
        }];
        let err = register_popup_owners(&nested, "main").expect_err("nested submenu rejected");
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);

        let oversized: Vec<NativeMenuEntry> = (0..=MAX_POPUP_MENU_ITEMS)
            .map(|i| {
                NativeMenuEntry::Item(NativeMenuItemSpec {
                    id: format!("id-{i}"),
                    label: "X".into(),
                    enabled: None,
                    checked: None,
                    icon: None,
                    shortcut: None,
                })
            })
            .collect();
        let err = register_popup_owners(&oversized, "main").expect_err("oversized menu rejected");
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);
    }
}
