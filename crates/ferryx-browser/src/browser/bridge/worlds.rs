use std::collections::HashMap;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::Value;

use super::cdp_order::CdpBridgeLifecycle;

/// The isolated world name, shared with the broker and Page.addScriptToEvaluateOnNewDocument.
pub const WORLD_NAME: &str = "ferryx-bridge";

/// Tracks the ferryx-bridge execution contexts of the main frame from CDP events.
///
/// One document can get several contexts named ferryx-bridge (WebView2 reports a new one
/// for every isolated world created under that name). The broker registered with
/// Page.addScriptToEvaluateOnNewDocument runs in the first one, so that one is the main
/// context, and a binding call from any of them is the bridge's own.
#[derive(Debug, Default, Clone)]
pub struct ContextTracker {
    main_frame_id: Option<String>,
    /// frameId -> ferryx-bridge context ids in creation order, for every frame (subframes are
    /// kept only so a later main-frame id can be resolved without waiting for another event).
    contexts: HashMap<String, Vec<i64>>,
}

impl ContextTracker {
    pub fn set_main_frame(&mut self, frame_id: String) {
        self.main_frame_id = Some(frame_id);
    }

    /// Page.frameNavigated: a frame without parentId is the main frame.
    pub fn on_frame_navigated(&mut self, params: &str) {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return;
        };
        let frame = &value["frame"];
        if frame.get("parentId").is_none_or(Value::is_null) {
            if let Some(id) = frame["id"].as_str() {
                self.main_frame_id = Some(id.to_string());
            }
        }
    }

    /// Runtime.executionContextCreated. Returns true when the new context is the main
    /// frame's first ferryx-bridge world of its document.
    pub fn on_context_created(&mut self, params: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return false;
        };
        let context = &value["context"];
        if context["name"].as_str() != Some(WORLD_NAME) {
            return false;
        }
        let aux = &context["auxData"];
        if aux["isDefault"].as_bool() == Some(true) {
            return false;
        }
        let (Some(id), Some(frame)) = (context["id"].as_i64(), aux["frameId"].as_str()) else {
            return false;
        };
        let ids = self.contexts.entry(frame.to_string()).or_default();
        ids.push(id);
        ids.len() == 1 && self.main_frame_id.as_deref() == Some(frame)
    }

    /// Records a world this module created itself with Page.createIsolatedWorld.
    pub fn on_world_created(&mut self, frame_id: &str, context_id: i64) {
        let ids = self.contexts.entry(frame_id.to_string()).or_default();
        if !ids.contains(&context_id) {
            ids.push(context_id);
        }
    }

    /// Runtime.executionContextDestroyed.
    pub fn on_context_destroyed(&mut self, params: &str) {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return;
        };
        if let Some(id) = value["executionContextId"].as_i64() {
            for ids in self.contexts.values_mut() {
                ids.retain(|existing| *existing != id);
            }
            self.contexts.retain(|_, ids| !ids.is_empty());
        }
    }

    /// Runtime.executionContextsCleared.
    pub fn on_contexts_cleared(&mut self) {
        self.contexts.clear();
    }

    pub fn main_frame_id(&self) -> Option<&str> {
        self.main_frame_id.as_deref()
    }

    pub fn main_context(&self) -> Option<i64> {
        self.main_contexts().first().copied()
    }

    /// Every live ferryx-bridge context of the main frame, oldest first.
    pub fn main_contexts(&self) -> &[i64] {
        self.main_frame_id
            .as_deref()
            .and_then(|frame| self.contexts.get(frame))
            .map_or(&[], Vec::as_slice)
    }
}

#[derive(Debug, Default)]
pub struct WorldState {
    pub tracker: ContextTracker,
    /// Setup ordering: Isolated only after binding, probe and broker registration;
    /// Downgraded is sticky and means binding and broker were removed.
    pub life: CdpBridgeLifecycle,
}

/// Keyed by webview label (eval_in_world only receives the webview).
pub static WORLDS: LazyLock<Mutex<HashMap<String, WorldState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn with_world<T>(label: &str, f: impl FnOnce(&mut WorldState) -> T) -> Option<T> {
    WORLDS.lock().get_mut(label).map(f)
}

/// Drops the per-webview world state when the browser session is removed.
pub fn forget_webview(label: &str) {
    WORLDS.lock().remove(label);
}
