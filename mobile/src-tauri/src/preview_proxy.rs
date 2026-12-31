//! Commands over [`ferryx_mobile_ffi::preview_proxy`], the loopback-only dev-server preview.

use std::sync::Arc;

use ferryx_mobile_ffi::attach_bridge::CommandError;
use ferryx_mobile_ffi::preview_proxy::{
    self as core, PreviewEvents, PreviewStartRequest, PreviewSummary, StartedPreview,
};
use tauri::Emitter;

use crate::attach_bridge::attach_dir;

const TICKET_NEEDED_EVENT: &str = "ferryx:preview-ticket-needed";

struct PageEvents(tauri::AppHandle);

impl PreviewEvents for PageEvents {
    fn ticket_needed(&self, site_id: String) {
        let _ = self.0.emit(
            TICKET_NEEDED_EVENT,
            serde_json::json!({ "siteId": site_id }),
        );
    }
}

#[tauri::command]
pub async fn preview_start(
    app: tauri::AppHandle,
    request: PreviewStartRequest,
) -> Result<StartedPreview, CommandError> {
    let dir = attach_dir(&app)?;
    Ok(core::start_preview(&dir, request, Arc::new(PageEvents(app))).await?)
}

#[tauri::command]
pub async fn preview_stop(site_id: String) -> bool {
    core::stop_preview(&site_id).await
}

#[tauri::command]
pub async fn preview_stop_all() {
    core::stop_all_previews().await;
}

#[tauri::command]
pub fn preview_list() -> Vec<PreviewSummary> {
    core::list_previews()
}

#[tauri::command]
pub fn preview_supply_ticket(site_id: String, ticket: String) -> Result<(), CommandError> {
    Ok(core::supply_ticket(&site_id, ticket)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_webview_csp_frames_only_loopback_http() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json");
        let csp = conf["app"]["security"]["csp"].as_str().expect("csp");
        let directive = |name: &str| {
            csp.split(';')
                .map(str::trim)
                .find_map(|part| part.strip_prefix(name).map(str::trim).map(str::to_owned))
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        assert_eq!(directive("frame-src "), "http://127.0.0.1:*");
        // The last two are the app's own mail protocol, by its iOS and Android names.
        assert_eq!(
            directive("connect-src "),
            "'self' https: wss: ferryx-mail: http://ferryx-mail.localhost"
        );
        assert!(
            !csp.split_whitespace().any(|token| token == "http:"),
            "{csp}"
        );
    }
}
