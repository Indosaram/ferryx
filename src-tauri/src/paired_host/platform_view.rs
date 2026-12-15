//! Generation-fenced platform observations, separate from the frozen HostView contract.
use crate::{remote::machine_protocol::Platform, scoped_contracts::Epoch};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

pub const PAIRED_HOST_PLATFORM_CHANGED_EVENT: &str = "paired_host_platform_changed";
pub const PAIRED_HOST_PLATFORM_CAPABILITY: &str = "pairedHostPlatformV1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPlatformView {
    pub host_id: String,
    pub generation: Epoch,
    pub platform: Platform,
    pub updated_at_ms: u64,
}

pub type PlatformSink = Arc<dyn Fn(HostPlatformView) + Send + Sync>;

#[derive(Default)]
pub(crate) struct PlatformBook {
    map: HashMap<String, HostPlatformView>,
}

impl PlatformBook {
    pub(crate) fn record_probe(&mut self, entry: HostPlatformView) -> bool {
        if let Some(current) = self.map.get(&entry.host_id) {
            if entry.generation.0 < current.generation.0
                || (entry.generation == current.generation
                    && entry.updated_at_ms < current.updated_at_ms)
                || current == &entry
            {
                return false;
            }
        }
        self.map.insert(entry.host_id.clone(), entry);
        true
    }

    pub(crate) fn seed_if_absent(&mut self, entry: HostPlatformView) -> bool {
        if self
            .map
            .get(&entry.host_id)
            .is_some_and(|current| current.generation.0 >= entry.generation.0)
        {
            return false;
        }
        self.map.insert(entry.host_id.clone(), entry);
        true
    }

    pub(crate) fn get(&self, host_id: &str, generation: Epoch) -> Option<&HostPlatformView> {
        self.map
            .get(host_id)
            .filter(|entry| entry.generation == generation)
    }

    pub(crate) fn remove(&mut self, host_id: &str) {
        self.map.remove(host_id);
    }
}
