//! Tailscale SSH host discovery, peer merge/pruning/deduplication, and reachability/daemon
//! sync orchestration (Tauri-free core of `ipc::ssh::cmd_ssh_sync_tailscale`).

use crate::discovery::tailscale::{
    TailscaleDiscoveryError, TailscaleDiscoveryProvider, TailscaleSshPeer, TailscaleSshStatus,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_paired_host_runtime::daemon_route::require_daemon;
use ferryx_ssh::daemon_probe;
#[cfg(test)]
use ferryx_ssh::ipc_ssh::persist_discovered_ssh_os;
use ferryx_ssh::ipc_ssh::{
    load_store, lock_ssh_store, now_millis, persist_discovered_ssh_os_batch, save_store,
    system_ssh_config_for_sync, Platform, SshHostStore, SshTailscaleSyncResult, SshTargetSummary,
    TargetSetupState,
};
use ferryx_ssh::runtime::{self, RemoteEnvironment, RemotePlatform};
use ferryx_ssh::{SshAuthMethod, SshHost, SshHostSource};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

static SSH_TAILSCALE_SYNC: AsyncMutex<()> = AsyncMutex::const_new(());

/// Runs one serialized Tailscale discovery + SSH host store sync pass against `path`.
pub async fn sync_tailscale(path: PathBuf) -> Result<SshTailscaleSyncResult, IpcError> {
    let _sync = SSH_TAILSCALE_SYNC.lock().await;
    match TailscaleDiscoveryProvider::new()
        .discover_ssh_status_async()
        .await
    {
        Err(TailscaleDiscoveryError::Timeout) => {
            let hosts = run_blocking(move || Ok(load_store(&path)?.hosts)).await?;
            Ok(SshTailscaleSyncResult {
                hosts,
                targets: Vec::new(),
                discovery_error: Some(
                    IpcError::new(
                        IpcErrorCode::Timeout,
                        "Tailscale status discovery timed out",
                    )
                    .with_details(serde_json::json!({"stage":"discovery"})),
                ),
            })
        }
        Err(error) => {
            let hosts = run_blocking(move || Ok(load_store(&path)?.hosts)).await?;
            let (code, stage) = match &error {
                TailscaleDiscoveryError::Command(_) => {
                    (IpcErrorCode::CliExecutableNotFound, "command")
                }
                TailscaleDiscoveryError::Parse(_) => (IpcErrorCode::InvalidRequest, "parse"),
                TailscaleDiscoveryError::Timeout => unreachable!(),
            };
            Ok(SshTailscaleSyncResult {
                hosts,
                targets: Vec::new(),
                discovery_error: Some(
                    IpcError::new(code, error.to_string())
                        .with_details(serde_json::json!({"stage":stage})),
                ),
            })
        }
        Ok(status) => sync_tailscale_peers(path, status).await,
    }
}

pub async fn sync_tailscale_peers(
    path: PathBuf,
    status: TailscaleSshStatus,
) -> Result<SshTailscaleSyncResult, IpcError> {
    let config_hosts = run_blocking(|| Ok(system_ssh_config_for_sync())).await?;
    sync_tailscale_peers_with(path, status, config_hosts, sync_tailscale_target).await
}

pub async fn sync_tailscale_peers_with<F, Fut>(
    path: PathBuf,
    status: TailscaleSshStatus,
    config_snapshot: Option<Vec<SshHost>>,
    provision: F,
) -> Result<SshTailscaleSyncResult, IpcError>
where
    F: Fn(SshHost, Option<String>) -> Fut + Clone,
    Fut: std::future::Future<Output = Result<SshTargetSummary, IpcError>> + Send + 'static,
{
    let self_ip = status.self_ipv4.clone();
    let peers = status.peers;
    let config_hosts = config_snapshot.clone().unwrap_or_default();
    let provisioning_peers: Vec<_> = peers
        .iter()
        .filter(|peer| {
            peer.online
                && !matches!(
                    peer.os.as_deref().map(str::to_ascii_lowercase).as_deref(),
                    Some("android" | "ios" | "ipados")
                )
        })
        .cloned()
        .collect();
    let merge_path = path.clone();
    let merge_peers = peers.clone();
    let merge_config_known = config_snapshot;
    let merge_self_ip = self_ip;
    let hosts = run_blocking(move || {
        let _guard = lock_ssh_store();
        let mut store = load_store(&merge_path)?;
        merge_tailscale_peers(&mut store, &merge_peers, &config_hosts);
        retain_vanished_hosts(
            &mut store,
            &merge_peers,
            merge_self_ip.as_deref(),
            merge_config_known.as_deref(),
        );
        dedupe_tailscale_rows(&mut store);
        save_store(&merge_path, &store)?;
        Ok(store.hosts)
    })
    .await?;
    let mut targets = peers
        .iter()
        .filter(|peer| {
            !peer.online
                || matches!(
                    peer.os.as_deref().map(str::to_ascii_lowercase).as_deref(),
                    Some("android" | "ios" | "ipados")
                )
        })
        .filter_map(|peer| {
            let host = hosts
                .iter()
                .find(|host| {
                    host.id == format!("tailscale:{}", peer.node_id)
                        || tailnet_host_matches(host, peer)
                })?
                .clone();
            let diagnostic = if !peer.online {
                IpcError::new(IpcErrorCode::HostUnavailable, "Tailscale peer is offline")
                    .with_details(serde_json::json!({"stage":"discovery","backendState":"offline"}))
            } else {
                IpcError::new(
                    IpcErrorCode::Unsupported,
                    "Unsupported Tailscale peer operating system",
                )
                .with_details(serde_json::json!({"stage":"platform","os":peer.os}))
            };
            let summary = SshTargetSummary {
                host,
                reachable: false,
                last_error: Some(diagnostic.message.clone()),
                environment: None,
                helper: Some(TargetSetupState::Unknown),
                diagnostic: Some(diagnostic),
                checked_at: now_millis(),
            };
            (summary.host.disabled != Some(true)).then_some(summary)
        })
        .collect::<Vec<_>>();
    let mut set = JoinSet::new();
    let mut pending = provisioning_peers.into_iter().filter_map(|peer| {
        let host = hosts.iter().find(|host| {
            host.id == format!("tailscale:{}", peer.node_id) || tailnet_host_matches(host, &peer)
        })?;
        (host.disabled != Some(true)).then_some((host.clone(), peer.os))
    });
    for _ in 0..4 {
        if let Some((host, os)) = pending.next() {
            set.spawn(ferryx_foundation::task::boxed(provision(host, os)));
        }
    }
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(target)) => targets.push(target),
            Ok(Err(error)) => return Err(error),
            Err(error) => {
                return Err(IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("Tailscale target task failed: {error}"),
                ))
            }
        }
        if let Some((host, os)) = pending.next() {
            set.spawn(ferryx_foundation::task::boxed(provision(host, os)));
        }
    }
    let (hosts, targets) = run_blocking(move || {
        let updates: Vec<(SshHost, Option<Platform>)> = targets
            .iter()
            .map(|target| {
                let os = target
                    .environment
                    .as_ref()
                    .and_then(|environment| environment.os);
                (target.host.clone(), os)
            })
            .collect();
        let (hosts, updated_hosts) = persist_discovered_ssh_os_batch(&path, &updates)?;
        let mut valid = Vec::with_capacity(targets.len());
        for (mut target, updated_host) in targets.into_iter().zip(updated_hosts) {
            if let Some(updated_host) = updated_host {
                target.host = updated_host;
                valid.push(target);
            }
        }
        Ok((hosts, valid))
    })
    .await?;
    Ok(SshTailscaleSyncResult {
        hosts,
        targets,
        discovery_error: None,
    })
}

pub async fn sync_tailscale_target(
    host: SshHost,
    os: Option<String>,
) -> Result<SshTargetSummary, IpcError> {
    let platform = match os.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("windows") => Some(RemotePlatform::Windows),
        Some("linux" | "darwin" | "macos" | "freebsd" | "openbsd") => Some(RemotePlatform::Posix),
        Some(_) => {
            return Ok(SshTargetSummary {
                host,
                reachable: false,
                last_error: Some("Unsupported Tailscale peer operating system".into()),
                environment: None,
                helper: Some(TargetSetupState::Unknown),
                diagnostic: Some(
                    IpcError::new(
                        IpcErrorCode::Unsupported,
                        "Unsupported Tailscale peer operating system",
                    )
                    .with_details(serde_json::json!({"stage":"platform"})),
                ),
                checked_at: now_millis(),
            })
        }
        None => None,
    };
    let probe_host = host.clone();
    let provision_host = host.clone();
    sync_tailscale_target_with(
        host,
        move || async move { runtime::detect_for(&probe_host, platform).await },
        // A target is ready once it runs an attach-capable Ferryx daemon; its panes open there.
        // Nothing is installed on it from here.
        move |_environment| async move {
            require_daemon(
                &provision_host.id,
                daemon_probe::probe(&provision_host).await?,
            )
        },
    )
    .await
}

pub async fn sync_tailscale_target_with<D, DFut, P, PFut>(
    host: SshHost,
    detect: D,
    provision: P,
) -> Result<SshTargetSummary, IpcError>
where
    D: FnOnce() -> DFut,
    DFut: std::future::Future<Output = Result<RemoteEnvironment, IpcError>>,
    P: FnOnce(RemoteEnvironment) -> PFut,
    PFut: std::future::Future<Output = Result<(), IpcError>>,
{
    let environment = match detect().await {
        Ok(environment) => environment,
        Err(error) => {
            return Ok(SshTargetSummary {
                host,
                reachable: false,
                last_error: Some(error.message.clone()),
                environment: None,
                helper: None,
                diagnostic: Some(error),
                checked_at: now_millis(),
            })
        }
    };
    let helper = match provision(environment.clone()).await {
        Ok(()) => Some(TargetSetupState::Installed),
        Err(error) => {
            return Ok(SshTargetSummary {
                host,
                reachable: true,
                last_error: Some(error.message.clone()),
                environment: Some(environment),
                helper: Some(TargetSetupState::Unknown),
                diagnostic: Some(error),
                checked_at: now_millis(),
            });
        }
    };
    Ok(SshTargetSummary {
        host,
        reachable: true,
        last_error: None,
        environment: Some(environment),
        helper,
        diagnostic: None,
        checked_at: now_millis(),
    })
}

pub fn normalize_platform_os(raw: Option<&str>) -> Option<Platform> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "darwin" | "macos" => Some(Platform::Macos),
        "linux" => Some(Platform::Linux),
        "windows" => Some(Platform::Windows),
        _ => None,
    }
}

pub fn merge_tailscale_peers(
    store: &mut SshHostStore,
    peers: &[TailscaleSshPeer],
    config_hosts: &[SshHost],
) {
    for peer in peers {
        let id = format!("tailscale:{}", peer.node_id);
        if store.tombstones.contains(&id) {
            continue;
        }
        if [
            Some(peer.ipv4.as_str()),
            Some(peer.hostname.as_str()),
            peer.dns_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|name| {
            store
                .tombstones
                .contains(&format!("tailscale-host:{}", name.to_ascii_lowercase()))
        }) {
            continue;
        }
        let saved = store.hosts.iter().find(|host| host.id == id).or_else(|| {
            store
                .hosts
                .iter()
                .find(|host| tailnet_host_matches(host, peer))
        });
        let matched = saved.or_else(|| {
            config_hosts
                .iter()
                .find(|host| tailnet_host_matches(host, peer))
        });
        let mut host = if let Some(existing) = matched {
            let mut host = existing.clone();
            if store.tombstones.contains(&host.key()) || store.tombstones.contains(&id) {
                continue;
            }
            if saved.is_none() {
                host.id = id.clone();
                host.source = SshHostSource::Tailscale;
            }
            if host.source == SshHostSource::Tailscale {
                host.hostname = peer.ipv4.clone();
            }
            host
        } else {
            SshHost {
                os: None,
                id: id.clone(),
                label: peer
                    .dns_name
                    .clone()
                    .unwrap_or_else(|| peer.hostname.clone()),
                hostname: peer.ipv4.clone(),
                username: None,
                port: None,
                identity_file: None,
                jump_host: None,
                source: SshHostSource::Tailscale,
                auth_method: SshAuthMethod::Agent,
                disabled: None,
                shell: None,
            }
        };
        if let Some(os) = normalize_platform_os(peer.os.as_deref()) {
            host.os = Some(os);
        }
        if let Some(index) = store.hosts.iter().position(|current| current.id == host.id) {
            store.hosts[index] = host;
        } else if !store.hosts.iter().any(|current| current.id == id) {
            store.hosts.push(host);
        }
    }
}

/// Drops rows whose upstream no longer reports the machine.
pub fn retain_vanished_hosts(
    store: &mut SshHostStore,
    peers: &[TailscaleSshPeer],
    self_ipv4: Option<&str>,
    config_hosts: Option<&[SshHost]>,
) {
    let config_ids: HashSet<&str> = config_hosts
        .iter()
        .flat_map(|hosts| hosts.iter().map(|host| host.id.as_str()))
        .collect();
    let live_peer = |host: &SshHost| {
        peers.iter().any(|peer| {
            peer.online
                && (host.id == format!("tailscale:{}", peer.node_id)
                    || tailnet_host_matches(host, peer))
        })
    };
    store.hosts.retain(|host| match host.source {
        SshHostSource::Manual => true,
        SshHostSource::Config => {
            config_hosts.is_none() || config_ids.contains(host.id.as_str()) || live_peer(host)
        }
        SshHostSource::Tailscale => {
            config_hosts.is_none()
                || host.disabled == Some(true)
                || live_peer(host)
                || self_ipv4.is_some_and(|ip| host.hostname.eq_ignore_ascii_case(ip))
                || config_hosts.is_some_and(|entries| config_owns(host, entries))
        }
    });
}

fn config_owns(host: &SshHost, config_hosts: &[SshHost]) -> bool {
    config_hosts.iter().any(|entry| {
        entry.hostname.eq_ignore_ascii_case(&host.hostname)
            || entry.label.eq_ignore_ascii_case(&host.label)
    })
}

/// Collapses discovered Tailscale rows that duplicate a user-owned row for the same machine.
pub fn dedupe_tailscale_rows(store: &mut SshHostStore) {
    let hosts = std::mem::take(&mut store.hosts);
    let discovered = |host: &SshHost| matches!(host.source, SshHostSource::Tailscale);
    let mut kept: Vec<SshHost> = Vec::with_capacity(hosts.len());
    for index in 0..hosts.len() {
        let host = &hosts[index];
        if !discovered(host) {
            kept.push(host.clone());
            continue;
        }
        let shadowed_by_user = hosts.iter().enumerate().any(|(other, candidate)| {
            other != index && !discovered(candidate) && same_machine(candidate, host)
        });
        let shadowed_by_kept = kept.iter().any(|existing| same_machine(existing, host));
        if !shadowed_by_user && !shadowed_by_kept {
            kept.push(host.clone());
        }
    }
    store.hosts = kept;
}

fn same_machine(left: &SshHost, right: &SshHost) -> bool {
    left.hostname.eq_ignore_ascii_case(&right.hostname)
        && match (left.username.as_deref(), right.username.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

fn tailnet_host_matches(host: &SshHost, peer: &TailscaleSshPeer) -> bool {
    let direct = [
        Some(peer.ipv4.as_str()),
        Some(peer.hostname.as_str()),
        peer.dns_name.as_deref(),
    ];
    if direct
        .iter()
        .flatten()
        .any(|name| host.hostname.eq_ignore_ascii_case(name))
    {
        return true;
    }
    let Some(dns) = peer.dns_name.as_deref() else {
        return false;
    };
    let short_dns = dns.split('.').next().unwrap_or(dns);
    host.hostname.parse::<Ipv4Addr>().is_err()
        && !host.hostname.contains('.')
        && host.hostname.eq_ignore_ascii_case(short_dns)
}

#[cfg(test)]
mod tailscale_sync_tests {
    use super::*;
    use ferryx_ssh::ipc_ssh::update_host_in_store;
    use ferryx_ssh::runtime::RemoteExecutor;
    use std::sync::Mutex;

    fn peer(id: &str, online: bool) -> TailscaleSshPeer {
        TailscaleSshPeer {
            node_id: id.into(),
            hostname: id.into(),
            dns_name: Some(format!("{id}.tailnet.ts.net")),
            ipv4: format!("100.64.0.{}", id.len()),
            online,
            os: Some("linux".into()),
        }
    }

    fn host(id: &str, name: &str, source: SshHostSource) -> SshHost {
        SshHost {
            os: None,
            id: id.into(),
            label: name.into(),
            hostname: name.into(),
            username: Some("alice".into()),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_test".into()),
            jump_host: Some("bastion".into()),
            source,
            auth_method: SshAuthMethod::Key,
            disabled: None,
            shell: None,
        }
    }

    #[test]
    fn merge_preserves_saved_identity_credentials_and_stable_node_updates() {
        let p = peer("node-a", true);
        let mut alias = host("cfg-box", &p.hostname, SshHostSource::Config);
        alias.os = Some(Platform::Linux);
        let mut store = SshHostStore {
            hosts: vec![alias.clone()],
            tombstones: Vec::new(),
        };
        merge_tailscale_peers(
            &mut store,
            std::slice::from_ref(&p),
            std::slice::from_ref(&alias),
        );
        assert_eq!(store.hosts, vec![alias.clone()]);
        let mut deleted = SshHostStore {
            hosts: Vec::new(),
            tombstones: vec![format!("tailscale-host:{}", p.hostname)],
        };
        merge_tailscale_peers(
            &mut deleted,
            std::slice::from_ref(&p),
            std::slice::from_ref(&alias),
        );
        assert!(deleted.hosts.is_empty());
        let mut imported = SshHostStore::default();
        merge_tailscale_peers(&mut imported, std::slice::from_ref(&p), &[alias]);
        assert_eq!(imported.hosts[0].id, "tailscale:node-a");
        assert_eq!(imported.hosts[0].username.as_deref(), Some("alice"));
        assert_eq!(imported.hosts[0].os, Some(Platform::Linux));
        imported.hosts[0].label = "Custom label".into();
        let changed = TailscaleSshPeer {
            ipv4: "100.64.9.9".into(),
            hostname: "new-name".into(),
            dns_name: None,
            ..p.clone()
        };
        merge_tailscale_peers(&mut imported, &[changed], &[]);
        assert_eq!(imported.hosts.len(), 1);
        assert_eq!(imported.hosts[0].hostname, "100.64.9.9");
        assert_eq!(imported.hosts[0].label, "Custom label");
        imported.hosts.clear();
        imported.tombstones.push("tailscale:node-a".into());
        merge_tailscale_peers(&mut imported, &[p], &[]);
        assert!(imported.hosts.is_empty());
    }

    #[test]
    fn platform_normalization_and_merge_updates_are_conservative() {
        for (raw, expected) in [
            ("darwin", Some(Platform::Macos)),
            ("MACOS", Some(Platform::Macos)),
            ("linux", Some(Platform::Linux)),
            ("windows", Some(Platform::Windows)),
            ("FreeBSD", None),
            ("malformed", None),
            ("", None),
        ] {
            assert_eq!(normalize_platform_os(Some(raw)), expected);
        }
        assert_eq!(normalize_platform_os(None), None);
        let mut p = peer("box", true);
        let mut store = SshHostStore::default();
        merge_tailscale_peers(&mut store, &[p.clone()], &[]);
        assert_eq!(store.hosts[0].os, Some(Platform::Linux));
        p.os = Some("darwin".into());
        merge_tailscale_peers(&mut store, &[p.clone()], &[]);
        assert_eq!(store.hosts[0].os, Some(Platform::Macos));
        p.os = Some("unknown".into());
        merge_tailscale_peers(&mut store, &[p], &[]);
        assert_eq!(store.hosts[0].os, Some(Platform::Macos));
    }

    fn discovered_environment() -> RemoteEnvironment {
        RemoteEnvironment {
            os: Some(Platform::Macos),
            platform: RemotePlatform::Posix,
            executor: RemoteExecutor::Sh,
            version: "Darwin".into(),
            home: "/Users/test".into(),
            temp: "/tmp".into(),
            git: true,
        }
    }

    #[tokio::test]
    async fn sync_saves_discovered_os_and_keeps_the_refreshed_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let status = TailscaleSshStatus {
            peers: vec![peer("box", true)],
            self_ipv4: None,
        };
        let result = sync_tailscale_peers_with(
            path.clone(),
            status,
            Some(Vec::new()),
            |host, _| async move {
                sync_tailscale_target_with(
                    host,
                    || async { Ok(discovered_environment()) },
                    |_| async { Ok(()) },
                )
                .await
            },
        )
        .await
        .unwrap();
        assert_eq!(result.targets.len(), 1);
        assert_eq!(result.hosts[0].os, Some(Platform::Macos));
        assert_eq!(result.targets[0].host, result.hosts[0]);
        assert_eq!(load_store(&path).unwrap().hosts, result.hosts);
    }

    #[tokio::test]
    async fn stale_probe_cannot_stamp_a_replaced_or_deleted_endpoint() {
        // Each barrier is registered before the probe task starts; no scheduling sleeps.
        for mutation in ["hostname", "username", "port", "jump_host", "delete"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hosts.json");
            let probed = host("same-id", "original", SshHostSource::Manual);
            save_store(
                &path,
                &SshHostStore {
                    hosts: vec![probed.clone()],
                    tombstones: Vec::new(),
                },
            )
            .unwrap();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
            let probe_path = path.clone();
            let pending = tokio::spawn(async move {
                started_tx.send(()).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), resume_rx)
                    .await
                    .unwrap()
                    .unwrap();
                persist_discovered_ssh_os(&probe_path, &probed, Some(Platform::Macos))
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
                .await
                .unwrap()
                .unwrap();
            {
                let _guard = lock_ssh_store();
                let mut current = load_store(&path).unwrap();
                match mutation {
                    "hostname" => current.hosts[0].hostname = "replacement".into(),
                    "username" => current.hosts[0].username = Some("replacement".into()),
                    "port" => current.hosts[0].port = Some(2223),
                    "jump_host" => current.hosts[0].jump_host = Some("replacement".into()),
                    "delete" => current.hosts.clear(),
                    _ => unreachable!(),
                }
                save_store(&path, &current).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            resume_tx.send(()).unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .is_none()
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn update_host_preserves_os_and_unknown_discovery_never_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let mut saved = host("box", "box", SshHostSource::Manual);
        saved.os = Some(Platform::Macos);
        update_host_in_store(&path, saved.clone()).unwrap();
        let mut edited = saved.clone();
        edited.os = None;
        edited.label = "renamed".into();
        let hosts = update_host_in_store(&path, edited.clone()).unwrap();
        assert_eq!(hosts[0].os, Some(Platform::Macos));
        assert_eq!(hosts[0].label, "renamed");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            persist_discovered_ssh_os(&path, &edited, None).unwrap(),
            Some(hosts[0].clone())
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            persist_discovered_ssh_os(&path, &edited, Some(Platform::Macos)).unwrap(),
            Some(hosts[0].clone())
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn update_host_clears_os_when_endpoint_changes() {
        for field in ["hostname", "username", "port", "jump_host"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hosts.json");
            let mut saved = host("box", "box", SshHostSource::Manual);
            saved.os = Some(Platform::Macos);
            update_host_in_store(&path, saved.clone()).unwrap();
            let mut edited = saved.clone();
            match field {
                "hostname" => edited.hostname = "other-box".into(),
                "username" => edited.username = Some("other-user".into()),
                "port" => edited.port = Some(2223),
                "jump_host" => edited.jump_host = Some("other-bastion".into()),
                _ => unreachable!(),
            }
            let hosts = update_host_in_store(&path, edited).unwrap();
            assert_eq!(hosts[0].os, None, "changing {field} must clear stale os");
        }
    }

    #[tokio::test]
    async fn sync_discards_targets_edited_or_deleted_while_detection_is_pending() {
        for deleted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hosts.json");
            let status = TailscaleSshStatus {
                peers: vec![peer("box", true)],
                self_ipv4: None,
            };
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
            let barriers = std::sync::Arc::new(Mutex::new(Some((started_tx, resume_rx))));
            let sync_path = path.clone();
            let pending = tokio::spawn(async move {
                sync_tailscale_peers_with(sync_path, status, Some(Vec::new()), move |host, _| {
                    let (started, resume) = barriers.lock().unwrap().take().unwrap();
                    async move {
                        sync_tailscale_target_with(
                            host,
                            || async move {
                                started.send(()).unwrap();
                                tokio::time::timeout(std::time::Duration::from_secs(5), resume)
                                    .await
                                    .unwrap()
                                    .unwrap();
                                Ok(discovered_environment())
                            },
                            |_| async { Ok(()) },
                        )
                        .await
                    }
                })
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
                .await
                .unwrap()
                .unwrap();
            {
                let _guard = lock_ssh_store();
                let mut current = load_store(&path).unwrap();
                if deleted {
                    current.hosts.clear();
                } else {
                    current.hosts[0].hostname = "replacement".into();
                    current.hosts[0].os = None;
                }
                save_store(&path, &current).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            resume_tx.send(()).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(result.targets.is_empty());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(result.hosts.iter().all(|host| host.os.is_none()));
        }
    }

    #[test]
    fn malformed_store_is_reported_without_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        std::fs::write(&path, b"{not-json").unwrap();
        let probed = host("box", "box", SshHostSource::Manual);
        assert!(persist_discovered_ssh_os(&path, &probed, Some(Platform::Linux)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not-json");
    }

    #[tokio::test]
    async fn production_orchestration_skips_ineligible_hosts_and_processes_entire_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let ids = [
            "disabled-a",
            "disabled-b",
            "disabled-c",
            "disabled-d",
            "online-a",
            "online-b",
            "offline",
            "mobile",
        ];
        let mut peers: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| TailscaleSshPeer {
                ipv4: format!("100.64.0.{}", index + 1),
                ..peer(id, *id != "offline")
            })
            .collect();
        peers.last_mut().unwrap().os = Some("android".into());
        let mut store = SshHostStore::default();
        merge_tailscale_peers(&mut store, &peers, &[]);
        for h in &mut store.hosts {
            if h.id.contains("disabled") {
                h.disabled = Some(true);
            }
        }
        save_store(&path, &store).unwrap();
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let status = TailscaleSshStatus {
            peers: peers.clone(),
            self_ipv4: None,
        };
        let result = sync_tailscale_peers_with(path, status, Some(Vec::new()), move |host, _| {
            let calls = recorded.clone();
            async move {
                calls.lock().unwrap().push(host.id.clone());
                Ok(SshTargetSummary {
                    host,
                    reachable: true,
                    last_error: None,
                    environment: None,
                    helper: Some(TargetSetupState::Installed),
                    diagnostic: None,
                    checked_at: 1,
                })
            }
        })
        .await
        .unwrap();
        let mut called = calls.lock().unwrap().clone();
        called.sort();
        assert_eq!(called, vec!["tailscale:online-a", "tailscale:online-b"]);
        // The offline peer's row is pruned, so it no longer has a host row to report against:
        // 7 rows survive (4 disabled + 2 online + the unsupported mobile peer) and the target
        // list is one unreachable mobile peer plus the two online provisions.
        assert_eq!(result.hosts.len(), 7);
        assert_eq!(result.targets.len(), 3);
        assert!(result
            .targets
            .iter()
            .filter(|t| !t.reachable)
            .all(|t| t.diagnostic.is_some()));
    }

    #[test]
    fn pruning_drops_vanished_peers_but_keeps_manual_disabled_and_self_rows() {
        let live = peer("live", true);
        let gone = peer("gone", false);
        let mut store = SshHostStore {
            hosts: vec![
                host("tailscale:live", &live.hostname, SshHostSource::Tailscale),
                host("tailscale:gone", &gone.hostname, SshHostSource::Tailscale),
                host("manual-box", "manual-box", SshHostSource::Manual),
                host("ssh-stale-alias", "stale-alias", SshHostSource::Config),
                host("self-address", "100.78.73.127", SshHostSource::Tailscale),
            ],
            tombstones: Vec::new(),
        };
        let mut config_owned = host(
            "tailscale:omarchy2",
            "100.106.164.55",
            SshHostSource::Tailscale,
        );
        config_owned.label = "omarchy2".into();
        let mut discovered_junk = host(
            "tailscale:codex-2",
            "100.102.43.7",
            SshHostSource::Tailscale,
        );
        discovered_junk.label = "codex-environment-2".into();
        store.hosts.push(config_owned);
        store.hosts.push(discovered_junk);
        let mut config_entry = host("ssh-omarchy2", "100.106.164.55", SshHostSource::Config);
        config_entry.label = "omarchy2".into();
        retain_vanished_hosts(
            &mut store,
            &[live, gone],
            Some("100.78.73.127"),
            Some(&[config_entry]),
        );
        let ids: Vec<&str> = store.hosts.iter().map(|host| host.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "tailscale:live",
                "manual-box",
                "self-address",
                "tailscale:omarchy2"
            ]
        );

        let mut store = SshHostStore {
            hosts: vec![host("ssh-kept", "kept", SshHostSource::Config)],
            tombstones: Vec::new(),
        };
        retain_vanished_hosts(&mut store, &[], None, None);
        assert_eq!(store.hosts.len(), 1);

        let mut store = SshHostStore {
            hosts: vec![host(
                "tailscale:maybe-ours",
                "100.102.43.7",
                SshHostSource::Tailscale,
            )],
            tombstones: Vec::new(),
        };
        retain_vanished_hosts(&mut store, &[], None, None);
        assert_eq!(
            store.hosts.len(),
            1,
            "an unreadable config must not prune discovered rows either"
        );

        let mut disabled = host("tailscale:sleeping", "sleeping", SshHostSource::Tailscale);
        disabled.disabled = Some(true);
        let mut store = SshHostStore {
            hosts: vec![disabled],
            tombstones: Vec::new(),
        };
        retain_vanished_hosts(&mut store, &[], None, Some(&[]));
        assert_eq!(store.hosts.len(), 1);
    }

    #[test]
    fn dedupe_drops_only_discovered_rows_shadowed_by_a_user_row() {
        let manual = host("mine", "100.65.239.35", SshHostSource::Manual);
        let imported = host("ssh-maho-mac", "100.65.239.35", SshHostSource::Config);
        let discovered = host(
            "tailscale:node-mac",
            "100.65.239.35",
            SshHostSource::Tailscale,
        );
        let mut store = SshHostStore {
            hosts: vec![discovered, imported.clone(), manual.clone()],
            tombstones: Vec::new(),
        };
        dedupe_tailscale_rows(&mut store);
        assert_eq!(
            store.hosts,
            vec![imported, manual],
            "the discovered row goes; both user rows stay"
        );

        let imported = host("ssh-maho-mac", "100.65.239.35", SshHostSource::Config);
        let discovered = host(
            "tailscale:node-mac",
            "100.65.239.35",
            SshHostSource::Tailscale,
        );
        let mut store = SshHostStore {
            hosts: vec![discovered, imported.clone()],
            tombstones: Vec::new(),
        };
        dedupe_tailscale_rows(&mut store);
        assert_eq!(store.hosts, vec![imported]);

        let lonely = host(
            "tailscale:node-lonely",
            "100.99.99.99",
            SshHostSource::Tailscale,
        );
        let mut store = SshHostStore {
            hosts: vec![lonely.clone()],
            tombstones: Vec::new(),
        };
        dedupe_tailscale_rows(&mut store);
        assert_eq!(store.hosts, vec![lonely]);

        let mut root = host("ssh-maho-mac-root", "100.65.239.35", SshHostSource::Config);
        root.username = Some("root".into());
        let mut store = SshHostStore {
            hosts: vec![
                host("ssh-maho-mac", "100.65.239.35", SshHostSource::Config),
                root.clone(),
            ],
            tombstones: Vec::new(),
        };
        dedupe_tailscale_rows(&mut store);
        assert_eq!(store.hosts.len(), 2);
        assert!(store.hosts.contains(&root));
    }

    #[test]
    fn dedupe_never_folds_two_config_aliases_of_the_same_machine() {
        let mut scalper = host("ssh-maho-scalper", "100.68.224.49", SshHostSource::Config);
        scalper.username = Some("sook".into());
        let mut steam = host("ssh-maho-steam", "100.68.224.49", SshHostSource::Config);
        steam.username = Some("sook".into());
        let mut primary = host("ssh-maho-win", "100.68.224.49", SshHostSource::Config);
        primary.username = Some("sook".into());
        let discovered = host(
            "tailscale:node-win",
            "100.68.224.49",
            SshHostSource::Tailscale,
        );
        let mut store = SshHostStore {
            hosts: vec![
                primary.clone(),
                scalper.clone(),
                steam.clone(),
                discovered.clone(),
            ],
            tombstones: Vec::new(),
        };
        dedupe_tailscale_rows(&mut store);
        assert_eq!(
            store.hosts.len(),
            4,
            "all three config aliases survive and the discovered row is not folded into them"
        );
        assert!(
            store.hosts.contains(&primary)
                && store.hosts.contains(&scalper)
                && store.hosts.contains(&steam)
        );
        assert!(store.hosts.contains(&discovered));
    }

    #[tokio::test]
    async fn target_reports_authentication_and_provisioning_failures() {
        let env = RemoteEnvironment {
            os: None,
            platform: RemotePlatform::Posix,
            executor: RemoteExecutor::Sh,
            version: "Linux".into(),
            home: "/home/test".into(),
            temp: "/tmp".into(),
            git: true,
        };
        let h = host("test", "host", SshHostSource::Tailscale);
        let failed = sync_tailscale_target_with(
            h.clone(),
            || async {
                Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "authentication failed",
                ))
            },
            |_| async { panic!("must not provision after failed detection") },
        )
        .await
        .unwrap();
        assert!(!failed.reachable);
        assert!(failed.diagnostic.is_some());
        let failed = sync_tailscale_target_with(
            h.clone(),
            || async { Ok(env.clone()) },
            |_| async {
                Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "helper startup failed",
                ))
            },
        )
        .await
        .unwrap();
        assert!(failed.reachable);
        assert_eq!(failed.helper, Some(TargetSetupState::Unknown));
        assert!(failed.diagnostic.is_some());
        let ready =
            sync_tailscale_target_with(h, || async { Ok(env.clone()) }, |_| async { Ok(()) })
                .await
                .unwrap();
        assert_eq!(ready.helper, Some(TargetSetupState::Installed));
        assert!(ready.diagnostic.is_none());
    }

    #[tokio::test]
    async fn sync_tailscale_peers_batches_os_persistence_across_many_peers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-hosts.json");
        let peers: Vec<TailscaleSshPeer> = (0..32usize)
            .map(|idx| TailscaleSshPeer {
                node_id: format!("node-{idx:02}"),
                hostname: format!("peer-{idx:02}"),
                dns_name: Some(format!("peer-{idx:02}.tailnet.ts.net")),
                ipv4: format!("100.64.0.{}", idx + 1),
                online: true,
                os: Some("linux".into()),
            })
            .collect();
        let status = TailscaleSshStatus {
            self_ipv4: Some("100.64.0.250".into()),
            peers,
        };
        let result = sync_tailscale_peers_with(
            path.clone(),
            status,
            Some(Vec::new()),
            |host, _| async move {
                Ok(SshTargetSummary {
                    host,
                    reachable: true,
                    last_error: None,
                    environment: Some(RemoteEnvironment {
                        os: Some(Platform::Linux),
                        platform: RemotePlatform::Posix,
                        executor: RemoteExecutor::Sh,
                        version: "Linux".into(),
                        home: "/home/test".into(),
                        temp: "/tmp".into(),
                        git: true,
                    }),
                    helper: Some(TargetSetupState::Installed),
                    diagnostic: None,
                    checked_at: now_millis(),
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(result.hosts.len(), 32);
        assert_eq!(result.targets.len(), 32);
        assert!(result.hosts.iter().all(|h| h.os == Some(Platform::Linux)));
        let persisted = load_store(&path).unwrap();
        assert_eq!(persisted.hosts.len(), 32);
        assert!(persisted
            .hosts
            .iter()
            .all(|h| h.os == Some(Platform::Linux)));
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_sync_tailscale_peers_100_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-hosts.json");
        let peers: Vec<TailscaleSshPeer> = (0..100usize)
            .map(|idx| TailscaleSshPeer {
                node_id: format!("bench-node-{idx:03}"),
                hostname: format!("bench-{idx:03}"),
                dns_name: Some(format!("bench-{idx:03}.tailnet.ts.net")),
                ipv4: format!("100.64.1.{}", idx + 1),
                online: true,
                os: Some("linux".into()),
            })
            .collect();
        let status = TailscaleSshStatus {
            self_ipv4: Some("100.64.1.250".into()),
            peers,
        };
        let started = std::time::Instant::now();
        let result =
            sync_tailscale_peers_with(path, status, Some(Vec::new()), |host, _| async move {
                Ok(SshTargetSummary {
                    host,
                    reachable: true,
                    last_error: None,
                    environment: Some(RemoteEnvironment {
                        os: Some(Platform::Linux),
                        platform: RemotePlatform::Posix,
                        executor: RemoteExecutor::Sh,
                        version: "Linux".into(),
                        home: "/home/test".into(),
                        temp: "/tmp".into(),
                        git: true,
                    }),
                    helper: Some(TargetSetupState::Installed),
                    diagnostic: None,
                    checked_at: now_millis(),
                })
            })
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(result.hosts.len(), 100);
        println!(
            "10WH_BENCH tailscale_ssh_sync::sync_tailscale_peers peers=100 elapsed_ms={elapsed_ms:.2}"
        );
    }
}
