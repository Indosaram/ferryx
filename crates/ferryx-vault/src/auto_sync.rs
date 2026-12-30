//! Automatic vault enrollment and sync with paired machines.
//!
//! Pairing a machine is the only step the owner takes. Once a paired host with a machine
//! `Control` grant is online, this daemon enrolls its vault device there through
//! `POST /api/v1/vault/join/auto`, binds the host's device here through the same
//! [`joiner::complete_join`] the code-confirmed path uses, and from then on keeps both vaults in
//! step:
//!
//! 1. the two device registries are exchanged as signed introductions, so a device enrolled on one
//!    machine is known on every machine it syncs with;
//! 2. the host's snapshot is pulled and merged here;
//! 3. this vault's snapshot is pushed when its item set changed since the last push.
//!
//! A round runs every [`SYNC_INTERVAL`] and whenever [`local_change`] is called (any owner write).
//! Each host keeps its own status for the Devices panel (`sync.status`), and a failing host backs
//! off up to [`MAX_BACKOFF`] without holding up the others. A host whose device the owner removed
//! here is never enrolled again until it is paired anew (a new pairing generation).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;

use super::account_mailbox_state::{
    load_account_sync_config, load_account_sync_telemetry, load_removal_state, plain_sync_error,
    DirectDeviceStatus, RemovalRotationStep, SealedVaultPolicyRecord, VaultDeviceSyncStatus,
    VaultSyncRoute, VaultSyncStatusReport, REMOVE_MACHINE_CONFIRM_TEXT,
};
use super::broker_host::{VaultBrokerError, VaultBrokerSlot};
use super::device_sync::{
    DevicePubkeys, SyncItemRecord, VaultDeviceIntroV1, VaultSyncV1, VAULT_CAUSAL_CAPABILITY,
};
use super::joiner::{self, SyncTransport};
use super::owner_ipc::{OwnerError, OwnerResult, PairedHostSyncTransport};
use super::policy_sync;
use ferryx_paired_host_runtime::client as paired_host_client;
use ferryx_paired_host_runtime::inventory::{GrantScope, HostView};
use ferryx_paired_host_runtime::service::PairedHostService;

/// Time between sync rounds when nothing wakes the coordinator earlier.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(20);
/// Longest wait before a failing host is tried again.
pub const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// Vault-home file mapping each paired host to the vault device it enrolled as.
const LINKS_FILE: &str = "paired-sync.json";
/// Status code for a host whose vault device the owner removed here.
const DEVICE_REMOVED: &str = "DEVICE_REMOVED";
/// Status code for a host whose vault was replaced since it was enrolled.
const HOST_VAULT_CHANGED: &str = "HOST_VAULT_CHANGED";
/// Upper bound on a host's reply to an introduction or join.
const SMALL_REPLY_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Links {
    #[serde(default)]
    hosts: BTreeMap<String, HostLink>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostLink {
    /// The host's vault device id, as its signed batches name it.
    host_device_id: String,
    /// Pairing generation the link was made under. A removed link is lifted by a new pairing.
    generation: String,
    /// The owner removed the host's device here; the host is not enrolled again automatically.
    #[serde(default)]
    removed: bool,
}

#[derive(Debug, Default)]
struct HostState {
    last_sync_at_ms: Option<u64>,
    last_error: Option<String>,
    failures: u32,
    retry_at: Option<Instant>,
    pushed_digest: Option<[u8; 32]>,
    pushed_policy_digest: Option<[u8; 32]>,
    introduced_digest: Option<[u8; 32]>,
    pushed_item_versions: BTreeMap<String, (i64, String, bool)>,
}

#[derive(Default)]
struct Coordinator {
    wake: Notify,
    hosts: std::sync::Mutex<HashMap<String, HostState>>,
    /// Set while a round runs, so the round's own owner writes do not schedule another round.
    in_round: std::sync::atomic::AtomicBool,
    /// Set while the account mailbox is applying pulled records, so pulls do not trigger a
    /// redundant account-mailbox push debounce.
    in_account_pull: std::sync::atomic::AtomicBool,
    /// Optional daemon browser-sync local-change notifier woken on vault writes (300 ms debounce).
    account_mailbox_wake: std::sync::Mutex<Option<Arc<Notify>>>,
}

fn coordinator() -> &'static Coordinator {
    static COORDINATOR: OnceLock<Coordinator> = OnceLock::new();
    COORDINATOR.get_or_init(Coordinator::default)
}

/// RAII guard suppressing account-mailbox push re-notifications while applying pulled records.
pub struct AccountPullGuard;

impl Drop for AccountPullGuard {
    fn drop(&mut self) {
        coordinator()
            .in_account_pull
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

pub fn enter_account_pull_guard() -> AccountPullGuard {
    coordinator()
        .in_account_pull
        .store(true, std::sync::atomic::Ordering::Release);
    AccountPullGuard
}

/// Registers (or clears) the daemon browser-sync local-change `Notify` woken whenever the local
/// vault mutates, so vault writes ride the shared 300 ms debounced push loop.
pub fn set_account_mailbox_wake(wake: Option<Arc<Notify>>) {
    if let Ok(mut slot) = coordinator().account_mailbox_wake.lock() {
        *slot = wake;
    }
}

/// Schedules a sync round soon. Called after owner writes; coalesced, and ignored while a round
/// is already running (that round's own writes would otherwise loop forever).
pub fn local_change() {
    let coordinator = coordinator();
    if !coordinator
        .in_round
        .load(std::sync::atomic::Ordering::Acquire)
    {
        coordinator.wake.notify_one();
    }
    if !coordinator
        .in_account_pull
        .load(std::sync::atomic::Ordering::Acquire)
    {
        if let Ok(slot) = coordinator.account_mailbox_wake.lock() {
            if let Some(wake) = slot.as_ref() {
                wake.notify_one();
            }
        }
    }
}

/// Marks any paired-host link pointing to `device_id` as removed so the direct 20 s exchange
/// stops syncing with it immediately after unified removal.
pub fn mark_device_removed_in_links(home: &Path, device_id: &str) {
    let mut links = load_links(home);
    let mut removed_hosts = Vec::new();
    for (host_id, link) in links.hosts.iter_mut() {
        if link.host_device_id == device_id && !link.removed {
            link.removed = true;
            removed_hosts.push(host_id.clone());
        }
    }
    if !removed_hosts.is_empty() {
        let _ = save_links(home, &links);
        for host_id in removed_hosts {
            forget_state(&host_id);
        }
    }
}

/// Returns vault device ids already marked `removed: true` in `<vault_home>/paired-sync.json`.
pub fn removed_device_ids_in_links(home: &Path) -> Vec<String> {
    load_links(home)
        .hosts
        .into_values()
        .filter(|link| link.removed)
        .map(|link| link.host_device_id)
        .collect()
}

/// Resolves the enrolled vault device id recorded for paired `host_id` (if not removed).
pub async fn host_vault_device_id(home: &Path, host_id: &str) -> Option<String> {
    let links = load_links_async(home).await;
    links
        .hosts
        .get(host_id)
        .filter(|link| !link.removed && !link.host_device_id.trim().is_empty())
        .map(|link| link.host_device_id.clone())
}

/// Starts the coordinator for this daemon generation. A predecessor's loop stops doing work as
/// soon as its broker is drained, because every round starts by asking for a live broker.
pub fn spawn(vault: Arc<VaultBrokerSlot>, paired_hosts: PairedHostService) {
    ferryx_foundation::task::spawn(async move {
        loop {
            tokio::select! {
                () = coordinator().wake.notified() => {}
                () = tokio::time::sleep(SYNC_INTERVAL) => {}
            }
            run_round(&vault, &paired_hosts).await;
        }
    });
}

/// Answers `sync.status`, `sync.now`, `sync.account_sync.get`, and
/// `sync.remove_machine_confirm_text`; `None` for every other method.
pub(crate) async fn try_dispatch(
    home: &Path,
    method: &str,
    paired_hosts: Option<&PairedHostService>,
) -> Option<OwnerResult> {
    match method {
        "sync.status" => Some(status(home, paired_hosts).await),
        "sync.now" => {
            let coordinator = coordinator();
            if let Ok(mut hosts) = coordinator.hosts.lock() {
                for state in hosts.values_mut() {
                    state.retry_at = None;
                }
            }
            coordinator.wake.notify_one();
            if let Ok(slot) = coordinator.account_mailbox_wake.lock() {
                if let Some(wake) = slot.as_ref() {
                    wake.notify_one();
                }
            }
            Some(Ok(json!({ "ok": true })))
        }
        "sync.account_sync.get" => {
            let home_owned = home.to_path_buf();
            let config = ferryx_foundation::task::spawn_blocking(move || {
                let cfg = load_account_sync_config(&home_owned);
                let pending = load_removal_state(&home_owned)
                    .is_some_and(|state| state.step != RemovalRotationStep::Done);
                (cfg, pending)
            })
            .await
            .unwrap_or_default();
            Some(Ok(json!({
                "explicitOverride": config.0.account_sync,
                "enabled": config.0.account_sync.unwrap_or(true),
                "rotationPending": config.1,
            })))
        }
        "sync.remove_machine_confirm_text" => Some(Ok(json!({
            "confirmText": REMOVE_MACHINE_CONFIRM_TEXT,
        }))),
        _ => None,
    }
}

fn eligible(host: &HostView) -> bool {
    host.grant_scope == GrantScope::Machine && host.unavailable_reason.is_none()
}

/// Builds the combined direct + account-mailbox per-device `vault status` report for `home`.
pub(crate) async fn status_report_for_home(
    home: &Path,
    paired_hosts: Option<&PairedHostService>,
) -> VaultSyncStatusReport {
    let hosts = match paired_hosts {
        Some(service) => service.list().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let links = load_links_async(home).await;
    let home_owned = home.to_path_buf();
    let (account_cfg, telemetry, removal, policy_sync_status, enrolled_devices, current_items) =
        ferryx_foundation::task::spawn_blocking(move || {
            let cfg = load_account_sync_config(&home_owned);
            let telemetry = load_account_sync_telemetry(&home_owned);
            let removal =
                load_removal_state(&home_owned).filter(|s| s.step != RemovalRotationStep::Done);
            let policy_status = policy_sync::load_policy_sync_status(&home_owned);
            let mut enrolled: Vec<(String, String)> = Vec::new();
            let mut loaded_from_store = false;
            if let Ok(identity) = super::owner_ipc::load_identity(&home_owned) {
                let own_id = identity.device_id().to_string();
                if let Ok(store) = super::device_sync::open_authorized_store(&home_owned, &identity)
                {
                    loaded_from_store = true;
                    if let Ok(devices) = store.list_devices() {
                        for device in devices {
                            if device.revoked_at.is_none() {
                                let id = device.device_id.to_string();
                                if id != own_id {
                                    enrolled.push((id, device.name));
                                }
                            }
                        }
                    }
                }
            }
            if !loaded_from_store {
                let db_path = home_owned.join("vault.db");
                if let Ok(conn) = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ) {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT device_id, name FROM devices WHERE revoked_at IS NULL \
                         ORDER BY added_at, device_id",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        }) {
                            for row in rows.flatten() {
                                enrolled.push(row);
                            }
                        }
                    }
                }
            }
            let items_map = load_item_versions_readonly(&home_owned).unwrap_or_default();
            (cfg, telemetry, removal, policy_status, enrolled, items_map)
        })
        .await
        .unwrap_or_else(|_| {
            (
                Default::default(),
                Default::default(),
                None,
                policy_sync::PolicySyncStatus::default(),
                Vec::new(),
                BTreeMap::new(),
            )
        });

    let direct_rows: Vec<DirectDeviceStatus> = {
        let states = coordinator().hosts.lock().ok();
        hosts
            .iter()
            .filter(|host| eligible(host))
            .map(|host| {
                let link = links.hosts.get(&host.host_id);
                let removed = link.is_some_and(|l| l.removed);
                let state = states.as_ref().and_then(|map| map.get(&host.host_id));
                let pending_count = match state {
                    Some(st) if !st.pushed_item_versions.is_empty() => current_items
                        .iter()
                        .filter(|(id, version)| st.pushed_item_versions.get(*id) != Some(*version))
                        .count(),
                    Some(st) if st.last_sync_at_ms.is_some() => current_items.len(),
                    _ => current_items.len(),
                };
                DirectDeviceStatus {
                    host_id: host.host_id.clone(),
                    display_label: host.display_label.clone(),
                    device_id: link
                        .filter(|l| !l.removed)
                        .map(|l| l.host_device_id.clone()),
                    online: host.online,
                    last_sync_at_ms: state.and_then(|s| s.last_sync_at_ms),
                    pending_count,
                    last_error: if removed {
                        Some(DEVICE_REMOVED.to_owned())
                    } else {
                        state.and_then(|s| s.last_error.clone())
                    },
                }
            })
            .collect()
    };

    let account_sync_enabled = account_cfg
        .account_sync
        .unwrap_or(telemetry.last_sync_at_ms.is_some());
    let direct_by_device: BTreeMap<&str, &DirectDeviceStatus> = direct_rows
        .iter()
        .filter_map(|row| row.device_id.as_deref().map(|id| (id, row)))
        .collect();

    let mut devices = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (device_id, name) in enrolled_devices {
        seen.insert(device_id.clone());
        let direct = direct_by_device.get(device_id.as_str()).copied();
        let direct_last = direct.and_then(|d| d.last_sync_at_ms);
        let direct_pending = direct.map_or(current_items.len(), |d| d.pending_count);
        let account_last = if account_sync_enabled {
            telemetry
                .device_last_sync_ms
                .get(&device_id)
                .copied()
                .or(telemetry.last_sync_at_ms)
        } else {
            None
        };
        let has_direct = direct.is_some_and(|d| d.last_sync_at_ms.is_some() || d.online);
        let has_account = account_sync_enabled && account_last.is_some();
        let (route, last_sync, pending_count) = match (has_direct, has_account) {
            (true, true) => (
                VaultSyncRoute::Both,
                direct_last.max(account_last),
                direct_pending.min(telemetry.pending_count),
            ),
            (true, false) => (VaultSyncRoute::Direct, direct_last, direct_pending),
            (false, true) => (
                VaultSyncRoute::Account,
                account_last,
                telemetry.pending_count,
            ),
            (false, false) => (
                VaultSyncRoute::None,
                None,
                if account_sync_enabled {
                    telemetry.pending_count
                } else {
                    direct_pending
                },
            ),
        };
        let last_error = direct.and_then(|d| d.last_error.clone());
        let plain_error = last_error.as_deref().map(plain_sync_error);
        devices.push(VaultDeviceSyncStatus {
            device_id,
            name: direct
                .map(|d| d.display_label.clone())
                .filter(|label| !label.is_empty())
                .unwrap_or(name),
            host_id: direct.map(|d| d.host_id.clone()),
            last_sync,
            route,
            pending_count,
            last_error,
            plain_error,
        });
    }

    for direct in direct_rows {
        let key_id = direct
            .device_id
            .clone()
            .unwrap_or_else(|| direct.host_id.clone());
        if seen.contains(&key_id) {
            continue;
        }
        let last_error = direct.last_error;
        let plain_error = last_error.as_deref().map(plain_sync_error);
        devices.push(VaultDeviceSyncStatus {
            device_id: key_id,
            name: direct.display_label,
            host_id: Some(direct.host_id),
            last_sync: direct.last_sync_at_ms,
            route: if direct.last_sync_at_ms.is_some() || direct.online {
                VaultSyncRoute::Direct
            } else {
                VaultSyncRoute::None
            },
            pending_count: direct.pending_count,
            last_error,
            plain_error,
        });
    }

    VaultSyncStatusReport {
        account_sync_enabled,
        rotation_pending: removal.is_some(),
        pending_rotation_device_id: removal.map(|s| s.target_device_id),
        account_last_sync: if account_sync_enabled {
            telemetry.last_sync_at_ms
        } else {
            None
        },
        account_pending_count: if account_sync_enabled {
            telemetry.pending_count
        } else {
            0
        },
        policy_sync: Some(policy_sync_status),
        devices,
    }
}

async fn status(home: &Path, paired_hosts: Option<&PairedHostService>) -> OwnerResult {
    let report = status_report_for_home(home, paired_hosts).await;
    let rows: Vec<Value> = if let Some(service) = paired_hosts {
        let hosts = service.list().await.unwrap_or_default();
        let links = load_links_async(home).await;
        let states = coordinator()
            .hosts
            .lock()
            .map_err(|_| VaultBrokerError::Unavailable)?;
        hosts
            .iter()
            .filter(|host| eligible(host))
            .map(|host| {
                let link = links.hosts.get(&host.host_id);
                let state = states.get(&host.host_id);
                let removed = link.is_some_and(|link| link.removed);
                let last_error = if removed {
                    Some(DEVICE_REMOVED.to_owned())
                } else {
                    state.and_then(|state| state.last_error.clone())
                };
                let plain_error = last_error.as_deref().map(plain_sync_error);
                json!({
                    "hostId": host.host_id,
                    "displayLabel": host.display_label,
                    "online": host.online,
                    "enrolled": link.is_some_and(|link| !link.removed),
                    "hostDeviceId": link.map(|link| link.host_device_id.clone()),
                    "lastSyncAt": state.and_then(|state| state.last_sync_at_ms),
                    "lastError": last_error,
                    "plainError": plain_error,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(json!({
        "hosts": rows,
        "accountSyncEnabled": report.account_sync_enabled,
        "rotationPending": report.rotation_pending,
        "pendingRotationDeviceId": report.pending_rotation_device_id,
        "accountLastSync": report.account_last_sync,
        "accountPendingCount": report.account_pending_count,
        "policySync": report.policy_sync,
        "confirmText": REMOVE_MACHINE_CONFIRM_TEXT,
        "devices": report.devices,
    }))
}

async fn run_round(vault: &Arc<VaultBrokerSlot>, paired_hosts: &PairedHostService) {
    if !vault.is_ready() || vault.has_holder() {
        return;
    }
    let Some(home) = vault
        .broker()
        .await
        .map(|broker| broker.home().to_path_buf())
    else {
        return;
    };
    let hosts = match paired_hosts.list().await {
        Ok(hosts) => hosts,
        Err(error) => {
            tracing::debug!(code = %error.code, "vault sync: paired hosts unavailable");
            return;
        }
    };
    let coordinator = coordinator();
    coordinator
        .in_round
        .store(true, std::sync::atomic::Ordering::Release);
    for host in hosts.iter().filter(|host| eligible(host) && host.online) {
        if !is_due(&host.host_id) {
            continue;
        }
        let outcome = sync_host(vault, paired_hosts, &home, host).await;
        record(&host.host_id, outcome);
    }
    coordinator
        .in_round
        .store(false, std::sync::atomic::Ordering::Release);
}

fn is_due(host_id: &str) -> bool {
    let Ok(hosts) = coordinator().hosts.lock() else {
        return true;
    };
    match hosts.get(host_id).and_then(|state| state.retry_at) {
        Some(retry_at) => Instant::now() >= retry_at,
        None => true,
    }
}

fn record(host_id: &str, outcome: Result<(), String>) {
    let Ok(mut hosts) = coordinator().hosts.lock() else {
        return;
    };
    let state = hosts.entry(host_id.to_owned()).or_default();
    match outcome {
        Ok(()) => {
            state.last_sync_at_ms = Some(now_ms());
            state.last_error = None;
            state.failures = 0;
            state.retry_at = None;
        }
        Err(code) => {
            tracing::info!(host_id, %code, "vault sync with paired host failed");
            state.failures = state.failures.saturating_add(1);
            state.retry_at = Some(Instant::now() + backoff(state.failures));
            state.last_error = Some(code);
        }
    }
}

/// `SYNC_INTERVAL * 2^(failures-1)`, capped at [`MAX_BACKOFF`].
fn backoff(failures: u32) -> Duration {
    let factor = 1_u32 << failures.saturating_sub(1).min(16);
    SYNC_INTERVAL.saturating_mul(factor).min(MAX_BACKOFF)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

async fn sync_host(
    vault: &VaultBrokerSlot,
    service: &PairedHostService,
    home: &Path,
    host: &HostView,
) -> Result<(), String> {
    let generation = host.generation.0.to_string();
    let mut links = load_links_async(home).await;
    let link = match links.hosts.get(&host.host_id).cloned() {
        Some(link) if link.removed && link.generation == generation => {
            return Err(DEVICE_REMOVED.to_owned());
        }
        Some(link) if !link.removed => Some(link),
        _ => None,
    };
    let link = match link {
        Some(link) => link,
        None => {
            let link = enroll(vault, service, home, host, generation).await?;
            links.hosts.insert(host.host_id.clone(), link.clone());
            save_links_async(home, links.clone()).await?;
            link
        }
    };
    let devices = owner(vault, "device.list", json!({})).await?;
    if device_revoked(&devices, &link.host_device_id) {
        links.hosts.insert(
            host.host_id.clone(),
            HostLink {
                removed: true,
                ..link
            },
        );
        save_links_async(home, links).await?;
        forget_state(&host.host_id);
        return Err(DEVICE_REMOVED.to_owned());
    }
    match exchange(vault, service, home, host, &link).await {
        Err(code) if code == HOST_VAULT_CHANGED => {
            // The host answers with a different vault than the one enrolled: drop the link so
            // the next round enrolls this device in the new vault.
            links.hosts.remove(&host.host_id);
            save_links_async(home, links).await?;
            forget_state(&host.host_id);
            Err(code)
        }
        other => other,
    }
}

fn capabilities_include(doc: &Value, capability: &str) -> bool {
    doc.get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|entry| entry.as_str() == Some(capability)))
}

fn intro_supports_causal(intro: &VaultDeviceIntroV1) -> bool {
    intro
        .capabilities
        .as_deref()
        .is_some_and(|caps| caps.iter().any(|cap| cap == VAULT_CAUSAL_CAPABILITY))
}

async fn host_supports_causal(service: &PairedHostService, host: &HostView) -> bool {
    host_call(service, host, "GET", "/api/v1/capabilities", None)
        .await
        .ok()
        .is_some_and(|doc| capabilities_include(&doc, VAULT_CAUSAL_CAPABILITY))
}

/// Introductions both ways, then pull, then push when the local item set changed.
async fn exchange(
    vault: &VaultBrokerSlot,
    service: &PairedHostService,
    home: &Path,
    host: &HostView,
    link: &HostLink,
) -> Result<(), String> {
    let host_advertises_causal = host_supports_causal(service, host).await;
    let local_intro = owner(
        vault,
        "device.introduction",
        json!({ "causal": host_advertises_causal }),
    )
    .await?;
    let intro_digest = digest(&json!({
        "causal": host_advertises_causal,
        "devices": local_intro.get("devices").unwrap_or(&Value::Null),
        "capabilities": local_intro.get("capabilities").unwrap_or(&Value::Null),
    }));
    if state_digest(&host.host_id, |state| state.introduced_digest) != Some(intro_digest) {
        let body = serde_json::to_vec(&local_intro).map_err(|_| "INVALID_SYNC_RECORD")?;
        host_call(
            service,
            host,
            "POST",
            "/api/v1/vault/devices/introduce",
            Some(&body),
        )
        .await?;
        set_state(&host.host_id, |state| {
            state.introduced_digest = Some(intro_digest);
        });
    }
    let intro_path = if host_advertises_causal {
        "/api/v1/vault/devices/introduction?causal=true"
    } else {
        "/api/v1/vault/devices/introduction"
    };
    let host_intro = host_call(service, host, "GET", intro_path, None).await?;
    let host_intro: VaultDeviceIntroV1 =
        serde_json::from_value(host_intro).map_err(|_| "INVALID_JOIN_REPLY".to_owned())?;
    if host_intro.sender_device_id != link.host_device_id {
        return Err(HOST_VAULT_CHANGED.to_owned());
    }
    owner(vault, "device.introduce", json!(host_intro)).await?;
    let peer_supports_causal = host_advertises_causal && intro_supports_causal(&host_intro);

    let transport = PairedHostSyncTransport::with_causal(
        service.clone(),
        host.host_id.clone(),
        peer_supports_causal,
    );
    let pulled = transport
        .snapshot()
        .await
        .map_err(|error| error.code().to_owned())?;
    if pulled
        .iter()
        .any(|batch| batch.sender_device_id != link.host_device_id)
    {
        return Err(HOST_VAULT_CHANGED.to_owned());
    }
    for batch in &pulled {
        owner(vault, "device.sync_apply", json!(batch)).await?;
    }

    if let (Some(prev_digest), Some(own_device_id)) = (
        state_digest(&host.host_id, |state| state.pushed_digest),
        local_intro
            .get("senderDeviceId")
            .and_then(Value::as_str)
            .map(str::to_owned),
    ) {
        let home_owned = home.to_path_buf();
        let fast_digest = ferryx_foundation::task::spawn_blocking(move || {
            fast_push_digest_from_home(&home_owned, &own_device_id, peer_supports_causal)
        })
        .await
        .ok()
        .flatten();
        if fast_digest == Some(prev_digest) {
            exchange_policy_direct(vault, service, host).await;
            return Ok(());
        }
    }

    let local = owner(
        vault,
        "device.sync_snapshot",
        json!({ "causal": peer_supports_causal }),
    )
    .await?;
    let batches: Vec<VaultSyncV1> =
        serde_json::from_value(local.get("batches").cloned().unwrap_or(Value::Null))
            .map_err(|_| "INVALID_SYNC_RECORD".to_owned())?;
    let items: Vec<_> = batches
        .iter()
        .flat_map(|batch| {
            batch.items.iter().map(|item| {
                (
                    &item.id,
                    item.version,
                    &item.writer_device_id,
                    item.deleted,
                    item.tombstone_blob_b64.is_some(),
                )
            })
        })
        .collect();
    let push_digest = digest(&json!({ "causal": peer_supports_causal, "items": items }));
    if state_digest(&host.host_id, |state| state.pushed_digest) != Some(push_digest) {
        for batch in &batches {
            transport
                .apply(batch)
                .await
                .map_err(|error| error.code().to_owned())?;
        }
        let pushed_versions: BTreeMap<String, (i64, String, bool)> = batches
            .iter()
            .flat_map(|batch| {
                batch.items.iter().map(|item| {
                    (
                        item.id.clone(),
                        (item.version, item.writer_device_id.clone(), item.deleted),
                    )
                })
            })
            .collect();
        set_state(&host.host_id, |state| {
            state.pushed_digest = Some(push_digest);
            state.pushed_item_versions = pushed_versions;
        });
    }

    // Best-effort direct owner policy exchange with peers that support `/api/v1/vault/policy`.
    // Older hosts answer `HOST_UNSUPPORTED` (HTTP 404) and are skipped quietly.
    exchange_policy_direct(vault, service, host).await;
    Ok(())
}

async fn exchange_policy_direct(
    vault: &VaultBrokerSlot,
    service: &PairedHostService,
    host: &HostView,
) {
    // 1. Pull peer's sealed policy and apply via `Broker::apply_synced_policy`.
    match host_call(service, host, "GET", "/api/v1/vault/policy", None).await {
        Ok(reply) => {
            if let Some(policy_val) = reply.get("policy").filter(|value| !value.is_null()) {
                if let Ok(sealed) =
                    serde_json::from_value::<SealedVaultPolicyRecord>(policy_val.clone())
                {
                    if let Err(error) = vault.apply_sealed_policy(sealed).await {
                        tracing::warn!(
                            host_id = %host.host_id,
                            code = error.code(),
                            "direct vault policy pull was refused or failed"
                        );
                    }
                }
            }
        }
        Err(code) if code == "HOST_UNSUPPORTED" => return,
        Err(code) => {
            tracing::debug!(
                host_id = %host.host_id,
                %code,
                "direct vault policy pull skipped"
            );
            return;
        }
    }

    // 2. Push our signed, age-sealed portable policy if it changed since last push to this host.
    let Ok(Some(local_policy)) = vault.export_sealed_policy().await else {
        return;
    };
    let Ok(policy_json) = serde_json::to_value(&local_policy) else {
        return;
    };
    let policy_digest = digest(&policy_json);
    if state_digest(&host.host_id, |state| state.pushed_policy_digest) == Some(policy_digest) {
        return;
    }
    let Ok(body) = serde_json::to_vec(&local_policy) else {
        return;
    };
    match host_call(service, host, "POST", "/api/v1/vault/policy", Some(&body)).await {
        Ok(_) => {
            set_state(&host.host_id, |state| {
                state.pushed_policy_digest = Some(policy_digest);
            });
        }
        Err(code) => {
            tracing::debug!(
                host_id = %host.host_id,
                %code,
                "direct vault policy push failed"
            );
        }
    }
}

/// Enrolls this vault on `host` and binds the host's device here.
async fn enroll(
    vault: &VaultBrokerSlot,
    service: &PairedHostService,
    home: &Path,
    host: &HostView,
    generation: String,
) -> Result<HostLink, String> {
    let _serialized = super::owner_ipc::join_confirm_lock().lock().await;
    if vault.broker().await.is_none() {
        return Err(VaultBrokerError::Unavailable.code().to_owned());
    }
    let home_owned = home.to_path_buf();
    let (identity, name) = ferryx_foundation::task::spawn_blocking(move || {
        let identity = super::owner_ipc::load_identity(&home_owned);
        let name = ferryx_remote_core::local_hostname::local_hostname_label_blocking()
            .unwrap_or_else(|| "Ferryx device".to_owned());
        (identity, name)
    })
    .await
    .map_err(|_| VaultBrokerError::Unavailable.code().to_owned())?;
    let identity = Arc::new(identity.map_err(|error| error.code().to_owned())?);
    let join = joiner::prepare_join(&identity, &name).map_err(|error| error.code().to_owned())?;
    let body = serde_json::to_vec(&join).map_err(|_| "INVALID_SYNC_RECORD".to_owned())?;
    let reply = host_call(
        service,
        host,
        "POST",
        "/api/v1/vault/join/auto",
        Some(&body),
    )
    .await?;
    let reply = serde_json::to_vec(&reply).map_err(|_| "INVALID_JOIN_REPLY".to_owned())?;
    let reply = joiner::parse_host_reply(&reply).map_err(|error| error.code().to_owned())?;
    let host_pubkeys: DevicePubkeys = reply.host_pubkeys;
    // Both sides derive this code from public inputs; the machine pairing stands in for the
    // owner comparing it, so it is passed straight through.
    let code =
        joiner::derive_join_sas(&join, &host_pubkeys).map_err(|error| error.code().to_owned())?;
    let host_advertises_causal = host_supports_causal(service, host).await;
    let transport = PairedHostSyncTransport::with_causal(
        service.clone(),
        host.host_id.clone(),
        host_advertises_causal,
    );
    let outcome = joiner::complete_join(home, &identity, &join, &host_pubkeys, &code, &transport)
        .await
        .map_err(|error| error.code().to_owned())?;
    let label = host.display_label.clone();
    let device_id = outcome.host_device_id.clone();
    let home_owned = home.to_path_buf();
    ferryx_foundation::task::spawn_blocking(move || {
        name_host_device(&home_owned, &identity, &device_id, &label)
    })
    .await
    .map_err(|_| VaultBrokerError::Unavailable.code().to_owned())??;
    tracing::info!(
        host_id = %host.host_id,
        pulled = outcome.pulled_items,
        "vault enrolled on paired host"
    );
    Ok(HostLink {
        host_device_id: outcome.host_device_id,
        generation,
        removed: false,
    })
}

/// Gives the host's device row the host's display label instead of the generic join name.
fn name_host_device(
    home: &Path,
    identity: &keyferryx_core::identity::Identity,
    device_id: &str,
    label: &str,
) -> Result<(), String> {
    let store_error = || super::device_sync::DeviceSyncError::Store.code().to_owned();
    let _lock = super::store_lock::acquire(home).map_err(|_| store_error())?;
    let mut store =
        super::device_sync::open_authorized_store(home, identity).map_err(|_| store_error())?;
    let id = device_id.parse().map_err(|_| store_error())?;
    let Some(device) = store.get_device(id).map_err(|_| store_error())? else {
        return Ok(());
    };
    if device.name == label || label.trim().is_empty() {
        return Ok(());
    }
    store
        .update_device(&keyferryx_core::store::Device {
            name: label.to_owned(),
            ..device
        })
        .map_err(|_| store_error())
}

fn device_revoked(devices: &Value, device_id: &str) -> bool {
    devices.as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row.get("deviceId").and_then(Value::as_str) == Some(device_id)
                && row
                    .get("revokedAt")
                    .is_some_and(|revoked| !revoked.is_null())
        })
    })
}

async fn owner(vault: &VaultBrokerSlot, method: &str, params: Value) -> Result<Value, String> {
    vault
        .owner(
            uuid::Uuid::new_v4().to_string(),
            json!({ "method": method, "params": params }),
        )
        .await
        .map_err(owner_code)
}

fn owner_code(error: OwnerError) -> String {
    match error {
        OwnerError::Broker(VaultBrokerError::DeviceSync(device)) => device.code().to_owned(),
        OwnerError::Broker(broker) => broker.code().to_owned(),
        OwnerError::Ipc(ipc) => ipc.code.to_string(),
    }
}

/// One machine-channel request to `host`; a non-2xx answer becomes its machine error code.
async fn host_call(
    service: &PairedHostService,
    host: &HostView,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<Value, String> {
    let response = paired_host_client::host_secure_request(
        service,
        &host.host_id,
        method,
        path,
        body,
        SMALL_REPLY_MAX_BYTES,
    )
    .await
    .map_err(|error| error.code)?;
    if !(200..300).contains(&response.status) {
        let code = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/error/code")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        // An older host has no such route: say so instead of a bare status.
        return Err(code.unwrap_or_else(|| {
            if response.status == 404 {
                "HOST_UNSUPPORTED".to_owned()
            } else {
                format!("HTTP_{}", response.status)
            }
        }));
    }
    serde_json::from_slice(&response.body).map_err(|_| "INVALID_JOIN_REPLY".to_owned())
}

fn digest(value: &Value) -> [u8; 32] {
    Sha256::digest(value.to_string().as_bytes()).into()
}

/// Reads `(version, writer_device_id, deleted)` for every item in `<home>/vault.db` in one
/// read-only SQLite metadata query without loading encrypted `blob` or `tombstone_blob` payloads.
fn load_item_versions_readonly(home: &Path) -> Option<BTreeMap<String, (i64, String, bool)>> {
    let db_path = home.join("vault.db");
    let conn =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    conn.busy_timeout(Duration::from_millis(5_000)).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT i.id, i.version, i.deleted, w.value \
             FROM items i \
             LEFT JOIN meta w ON w.key = 'sync_writer:' || i.id \
             ORDER BY i.id",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            let writer = row
                .get::<_, Option<Vec<u8>>>(3)?
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                writer,
                row.get::<_, i64>(2)? != 0,
            ))
        })
        .ok()?;
    let mut items_map = BTreeMap::new();
    for (id, version, writer, deleted) in rows.flatten() {
        items_map.insert(id, (version, writer, deleted));
    }
    Some(items_map)
}

/// Computes the exact steady-state `push_digest` from SQLite metadata alone (matching the SHA-256
/// over `device.sync_snapshot` byte-for-byte) so unchanged 20-second sync ticks skip reading
/// encrypted blobs, base64 encoding, Ed25519 signing, and batch serialization.
fn fast_push_digest_from_home(
    home: &Path,
    own_device_id: &str,
    peer_supports_causal: bool,
) -> Option<[u8; 32]> {
    if own_device_id.is_empty() {
        return None;
    }
    let db_path = home.join("vault.db");
    let conn =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    conn.busy_timeout(Duration::from_millis(5_000)).ok()?;
    fast_push_digest_from_conn(&conn, own_device_id, peer_supports_causal)
}

fn fast_push_digest_from_conn(
    conn: &rusqlite::Connection,
    own_device_id: &str,
    peer_supports_causal: bool,
) -> Option<[u8; 32]> {
    let mut entries: Vec<(String, i64, String, bool, bool)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT \
                     i.id, \
                     i.version, \
                     i.deleted, \
                     i.tombstone_blob IS NOT NULL, \
                     w.value, \
                     s.value \
                 FROM items i \
                 LEFT JOIN meta w ON w.key = 'sync_writer:' || i.id \
                 LEFT JOIN meta s ON s.key = 'vault.sync_signature:' || i.id \
                 ORDER BY i.id",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                    row.get::<_, Option<Vec<u8>>>(5)?,
                ))
            })
            .ok()?;
        for row in rows {
            let (id, version, deleted, has_db_tombstone, writer_bytes, sig_bytes) = row.ok()?;
            let row_writer = writer_bytes
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
            let relayed_tombstone_sig = if row_writer.is_empty() || row_writer == own_device_id {
                None
            } else {
                sig_bytes.as_deref().and_then(|bytes| {
                    super::device_sync::cached_signature_has_tombstone(bytes, version)
                })
            };
            let (writer_device_id, has_tombstone_blob) = match relayed_tombstone_sig {
                Some(has_tsig) => (
                    row_writer,
                    peer_supports_causal && deleted && has_db_tombstone && has_tsig,
                ),
                None => (
                    own_device_id.to_owned(),
                    peer_supports_causal && has_db_tombstone,
                ),
            };
            entries.push((id, version, writer_device_id, deleted, has_tombstone_blob));
        }
    }

    let parked_index_bytes: Option<Vec<u8>> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [super::device_sync::PARKED_ITEM_INDEX_KEY],
            |row| row.get(0),
        )
        .ok();
    if let Some(bytes) = parked_index_bytes.filter(|bytes| !bytes.is_empty()) {
        let parked_ids: std::collections::BTreeSet<String> = serde_json::from_slice(&bytes).ok()?;
        if !parked_ids.is_empty() {
            let item_count = entries.len();
            let mut added_parked = false;
            for id_str in parked_ids {
                if entries[..item_count]
                    .binary_search_by(|entry| entry.0.as_str().cmp(id_str.as_str()))
                    .is_ok()
                {
                    continue;
                }
                let parked_key =
                    format!("{}{id_str}", super::device_sync::PARKED_RECORD_KEY_PREFIX);
                let record_bytes: Option<Vec<u8>> = conn
                    .query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        [parked_key],
                        |row| row.get(0),
                    )
                    .ok();
                if let Some(record_bytes) = record_bytes.filter(|b| !b.is_empty()) {
                    let records: Vec<SyncItemRecord> =
                        serde_json::from_slice(&record_bytes).ok()?;
                    if let Some(parked) = records.into_iter().next() {
                        entries.push((
                            parked.id,
                            parked.version,
                            parked.writer_device_id,
                            parked.deleted,
                            peer_supports_causal && parked.tombstone_blob_b64.is_some(),
                        ));
                        added_parked = true;
                    }
                }
            }
            if added_parked {
                entries.sort_by(|left, right| left.0.cmp(&right.0));
            }
        }
    }

    Some(digest(&json!({
        "causal": peer_supports_causal,
        "items": entries,
    })))
}

fn state_digest(
    host_id: &str,
    read: impl FnOnce(&HostState) -> Option<[u8; 32]>,
) -> Option<[u8; 32]> {
    coordinator()
        .hosts
        .lock()
        .ok()
        .and_then(|hosts| hosts.get(host_id).and_then(read))
}

fn set_state(host_id: &str, write: impl FnOnce(&mut HostState)) {
    if let Ok(mut hosts) = coordinator().hosts.lock() {
        write(hosts.entry(host_id.to_owned()).or_default());
    }
}

fn forget_state(host_id: &str) {
    if let Ok(mut hosts) = coordinator().hosts.lock() {
        hosts.remove(host_id);
    }
}

fn links_path(home: &Path) -> PathBuf {
    home.join(LINKS_FILE)
}

/// Missing or unreadable links read as none: the worst case is one more idempotent enrollment.
fn load_links(home: &Path) -> Links {
    match std::fs::read(links_path(home)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(%error, "vault paired-sync links are unreadable; starting empty");
            Links::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Links::default(),
        Err(error) => {
            tracing::warn!(%error, "vault paired-sync links could not be read");
            Links::default()
        }
    }
}

fn save_links(home: &Path, links: &Links) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(links).map_err(std::io::Error::other)?;
    let path = links_path(home);
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, &path)
}

async fn load_links_async(home: &Path) -> Links {
    let home = home.to_path_buf();
    ferryx_foundation::task::spawn_blocking(move || load_links(&home))
        .await
        .unwrap_or_default()
}

async fn save_links_async(home: &Path, links: Links) -> Result<(), String> {
    let home = home.to_path_buf();
    ferryx_foundation::task::spawn_blocking(move || save_links(&home, &links))
        .await
        .map_err(|_| "VAULT_STORE_ERROR".to_owned())?
        .map_err(|error| {
            tracing::warn!(%error, "vault paired-sync links could not be saved");
            "VAULT_STORE_ERROR".to_owned()
        })
}

#[cfg(test)]
mod tests;
