//! Re-exports the in-process Noise IK E2E mock relay from `ferryx-paired-host-runtime`
//! alongside the `src-tauri`-only helpers that pair against a live `RelayClient` and
//! `RemoteGatewayState`.

use std::time::Duration;

use crate::remote::{
    attach_identity::load_or_generate_canonical_attach_identity,
    auth::{AuthManager, DeviceAccessScope, DevicePermission},
    relay_client::RelayClient,
    state::RemoteGatewayState,
};
#[allow(unused_imports)]
pub(crate) use ferryx_paired_host_runtime::test_e2e_relay::{
    AllocationHook, MockE2eDirect, MockE2eRelay,
};

use super::{
    inventory::{GrantScope, HostAttach, HostView, Pairing},
    service::PairedHostService,
};

/// Pairs `service` with a running host over its relay, the way an account grant does: the host
/// issues a single-use grant and trades it for a device bound to this client's attach key. The
/// host's control channel must answer one round trip first, so the machine is reachable.
pub(crate) async fn pair_running_host(
    service: &PairedHostService,
    relay: &RelayClient,
    auth: &AuthManager,
    relay_origin: &str,
    scope: DeviceAccessScope,
) -> anyhow::Result<HostView> {
    relay_ready(relay).await?;
    let grant = auth
        .issue_test_grant(DevicePermission::Control, scope)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (client_key, machine_key) = crate::ipc::run_blocking(|| {
        let client = super::secure_http::client_attach_public_key()
            .map_err(|error| crate::ipc::IpcError::internal(error.code))?;
        let machine = load_or_generate_canonical_attach_identity()
            .map_err(|error| crate::ipc::IpcError::internal(error.to_string()))?;
        Ok((client, machine.public_key))
    })
    .await
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (token, device) = auth
        .exchange_pairing_code_from(&grant, "Ferryx Desktop", None, Some(&client_key), None)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    service
        .test_pair_announced(
            Pairing {
                relay_origin: relay_origin.to_owned(),
                machine_id: relay.machine_id().to_owned(),
                display_label: "Fixture host".into(),
                grant_scope: match scope {
                    DeviceAccessScope::Machine => GrantScope::Machine,
                    DeviceAccessScope::Mirror => GrantScope::Mirror,
                },
                device_token: token,
            },
            &device.id,
            HostAttach {
                machine_attach_public_key: machine_key,
                enrollment_epoch: String::new(),
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.code))
}

/// [`pair_running_host`] for a daemon whose gateway runs in relay mode, at machine scope.
pub(crate) async fn pair_gateway(
    service: &PairedHostService,
    gateway: &RemoteGatewayState,
    relay_origin: &str,
) -> anyhow::Result<HostView> {
    pair_gateway_at(service, gateway, relay_origin, DeviceAccessScope::Machine).await
}

/// [`pair_gateway`] at an explicit scope.
pub(crate) async fn pair_gateway_at(
    service: &PairedHostService,
    gateway: &RemoteGatewayState,
    relay_origin: &str,
    scope: DeviceAccessScope,
) -> anyhow::Result<HostView> {
    let relay = gateway
        .relay_client
        .read()
        .clone()
        .ok_or_else(|| anyhow::anyhow!("relay client not published"))?;
    pair_running_host(service, &relay, &gateway.auth_manager, relay_origin, scope).await
}

/// Waits until the relay serves `relay`'s control channel, proved by one allocation it answers.
pub(crate) async fn relay_ready(relay: &RelayClient) -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(30),
        relay.subscribe_lease_capability().wait_for(Option::is_some),
    )
    .await??;
    relay.allocate_opaque_session().await?;
    Ok(())
}
