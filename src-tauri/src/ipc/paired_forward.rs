//! Thin Tauri command adapter over [`PairedPortForwardManager`] for cross-platform paired-host
//! local loopback port forwarding (`tcp_forward_v1`).

use std::sync::Arc;
use tauri::State;

use crate::daemon::DaemonClient;
use crate::paired_host::client::ClientError;
use crate::paired_host::service::InventoryChangeEvent;
use crate::scoped_contracts::Epoch;
use ferryx_daemon_client::paired_host::port_forward::{
    DaemonTcpForwardConnector, PairedForwardView, PairedPortForwardManager,
};

/// Tauri-managed state holding all active paired local port forwards for this desktop process.
pub struct PairedPortForwards {
    daemon: Arc<DaemonClient>,
    inner: Arc<
        PairedPortForwardManager<DaemonTcpForwardConnector<crate::daemon::client::ServerLifecycle>>,
    >,
}

impl PairedPortForwards {
    pub fn new(daemon: Arc<DaemonClient>) -> Self {
        Self {
            inner: Arc::new(PairedPortForwardManager::new(Arc::new(
                DaemonTcpForwardConnector::new(Arc::clone(&daemon)),
            ))),
            daemon,
        }
    }

    pub fn stop_all(&self) -> usize {
        self.inner.stop_all()
    }

    fn spawn_reset_reconciliation(&self) {
        let daemon = Arc::clone(&self.daemon);
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(ferryx_foundation::task::boxed(async move {
                if let Ok(hosts) = daemon.paired_host_list().await {
                    let live: Vec<(String, Epoch, bool)> = hosts
                        .into_iter()
                        .map(|h| {
                            (
                                h.host_id,
                                h.generation,
                                matches!(
                                    h.auth_status,
                                    crate::paired_host::inventory::AuthStatus::Paired
                                ),
                            )
                        })
                        .collect();
                    let _ = inner.reconcile_against_live_hosts(&live);
                }
            }));
        }
    }

    pub fn reconcile_inventory_payload(&self, payload: &serde_json::Value) {
        let event_type = payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if event_type == "reset" {
            self.spawn_reset_reconciliation();
            return;
        }
        let _ = self.inner.reconcile_inventory_payload(payload);
    }

    pub fn reconcile_inventory_event(&self, event: &InventoryChangeEvent) {
        if event.r#type.trim().eq_ignore_ascii_case("reset") {
            self.spawn_reset_reconciliation();
            return;
        }
        let host_id = event
            .host_id
            .as_deref()
            .or_else(|| event.host.as_ref().map(|h| h.host_id.as_str()));
        let generation = event
            .generation
            .as_deref()
            .and_then(|raw| raw.parse::<u64>().ok())
            .map(Epoch)
            .or_else(|| event.host.as_ref().map(|h| h.generation));
        let is_paired = event.host.as_ref().map(|h| {
            matches!(
                h.auth_status,
                crate::paired_host::inventory::AuthStatus::Paired
            )
        });
        let _ =
            self.inner
                .reconcile_inventory_change(&event.r#type, host_id, generation, is_paired);
    }
}

#[tauri::command]
pub async fn cmd_paired_forward_start(
    forwards: State<'_, PairedPortForwards>,
    host_id: String,
    generation: Epoch,
    remote_host: String,
    remote_port: u16,
    preferred_local_port: Option<u16>,
    fallback_ipv6_loopback: Option<bool>,
) -> Result<PairedForwardView, ClientError> {
    forwards
        .inner
        .start(
            host_id,
            generation,
            remote_host,
            remote_port,
            preferred_local_port,
            fallback_ipv6_loopback.unwrap_or(false),
        )
        .await
}

#[tauri::command]
pub async fn cmd_paired_forward_list(
    forwards: State<'_, PairedPortForwards>,
) -> Result<Vec<PairedForwardView>, ClientError> {
    Ok(forwards.inner.list())
}

#[tauri::command]
pub async fn cmd_paired_forward_stop(
    forwards: State<'_, PairedPortForwards>,
    forward_id: String,
) -> Result<bool, ClientError> {
    Ok(forwards.inner.stop(&forward_id))
}
