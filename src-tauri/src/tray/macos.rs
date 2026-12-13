//! macOS tray: a monochrome template icon in the menu bar, with the attention count as the
//! status item's title text next to it.

use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::Runtime;

use crate::notification::format_badge_label;

pub(super) fn configure<R: Runtime>(builder: TrayIconBuilder<R>) -> TrayIconBuilder<R> {
    builder.icon_as_template(true)
}

pub(super) fn apply_count<R: Runtime>(tray: &TrayIcon<R>, count: u32) -> tauri::Result<()> {
    tray.set_title(format_badge_label(count))
}
