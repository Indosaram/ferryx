use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DomElementBox {
    pub id: String,
    pub tag: String,
    pub bounds: [f64; 4], // [x, y, width, height]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DesignModeSnapshot {
    pub session_id: String,
    pub timestamp_ms: u64,
    pub screenshot_png_base64: String,
    #[serde(default)]
    pub outer_html: String,
    #[serde(default)]
    pub css: String,
    pub dom_elements: Vec<DomElementBox>,
    /// The picked element's ref in the tab's observe store (Chromium engine tabs): the name a
    /// browser `observe` gives the same element, which `act` accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct DesignModeStagingStore {
    snapshots: Arc<RwLock<HashMap<String, DesignModeSnapshot>>>,
}

impl DesignModeStagingStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stage(&self, snapshot: DesignModeSnapshot) {
        let mut lock = self.snapshots.write().unwrap();
        lock.insert(snapshot.session_id.clone(), snapshot);
    }

    pub fn get(&self, session_id: &str) -> Option<DesignModeSnapshot> {
        let lock = self.snapshots.read().unwrap();
        lock.get(session_id).cloned()
    }
}

pub fn shared_staging_store() -> &'static DesignModeStagingStore {
    use std::sync::OnceLock;
    static STORE: OnceLock<DesignModeStagingStore> = OnceLock::new();
    STORE.get_or_init(DesignModeStagingStore::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_design_mode_snapshot_staging() {
        let snapshot = DesignModeSnapshot {
            session_id: "session-123".to_string(),
            timestamp_ms: 1_694_012_345_678,
            screenshot_png_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_string(),
            outer_html: String::new(),
            css: String::new(),
            element_ref: None,
            dom_elements: vec![
                DomElementBox {
                    id: "el-1".to_string(),
                    tag: "button".to_string(),
                    bounds: [10.0, 20.0, 100.0, 40.0],
                    text: Some("Submit".to_string()),
                },
                DomElementBox {
                    id: "el-2".to_string(),
                    tag: "div".to_string(),
                    bounds: [0.0, 0.0, 800.0, 600.0],
                    text: None,
                },
            ],
        };

        let store = DesignModeStagingStore::new();
        store.stage(snapshot.clone());

        let retrieved = store.get("session-123").expect("snapshot should be staged");
        assert_eq!(retrieved, snapshot);
    }
}
