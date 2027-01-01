//! The attach key of this phone, the pinned machine keys, and tunnels.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::attach_bridge::{
    self, BridgeError, NativeDirectProbeRequest, ProvenRoute, StreamParams,
};
use crate::platform;
use crate::runtime::run;
use crate::tunnel::{ByteCarrier, Tunnel};

/// Where this app keeps its attach key and pins.
pub(super) fn attach_dir() -> Result<PathBuf, BridgeError> {
    platform::app_data_dir()
        .map(|dir| attach_bridge::attach_dir(&dir))
        .map_err(|_| BridgeError::StoreFailed)
}

/// The public half of this phone's attach key, made on first use, for account registration.
#[uniffi::export]
pub async fn attach_public_key() -> Result<String, BridgeError> {
    run(async { attach_bridge::client_public_key(&attach_dir()?).await }).await
}

/// Dials a direct route and completes the handshake, which proves the pinned machine answers
/// there. Sends no application byte.
#[uniffi::export]
pub async fn probe_direct_route(
    request: NativeDirectProbeRequest,
) -> Result<ProvenRoute, BridgeError> {
    run(async move {
        let dir = attach_dir()?;
        let identity = attach_bridge::device_identity(&dir).await?;
        attach_bridge::prove_direct_route(&dir, &identity, &request).await
    })
    .await
}

/// Forgets the pinned key of a machine. Call it only when the user chooses to sign in again after
/// `MachineKeyChanged`: that is their decision to trust the machine anew.
#[uniffi::export]
pub async fn forget_machine_key(machine_id: String) -> Result<(), BridgeError> {
    run(async move { attach_bridge::forget_pin(&attach_dir()?, machine_id).await }).await
}

/// Opens a tunnel over the direct route of `params` when it has one, else over its relay.
#[uniffi::export]
pub async fn open_tunnel(
    params: StreamParams,
    timeout_ms: u32,
) -> Result<Arc<Tunnel>, BridgeError> {
    run(async move { Tunnel::open(&attach_dir()?, &params, wait(timeout_ms)).await }).await
}

/// Opens a tunnel over a transport JavaScript owns, such as a WebRTC data channel. The carrier is
/// closed when the tunnel ends or does not open.
#[uniffi::export]
pub async fn open_tunnel_over(
    params: StreamParams,
    carrier: Arc<dyn ByteCarrier>,
    timeout_ms: u32,
) -> Result<Arc<Tunnel>, BridgeError> {
    run(async move {
        match attach_dir() {
            Ok(dir) => Tunnel::open_over(&dir, &params, carrier, wait(timeout_ms)).await,
            Err(error) => {
                Tunnel::discard(carrier);
                Err(error)
            }
        }
    })
    .await
}

fn wait(timeout_ms: u32) -> Duration {
    Duration::from_millis(timeout_ms.into())
}

#[uniffi::export]
impl Tunnel {
    /// The next plaintext bytes, or nothing once the stream is over. A read the caller abandons
    /// loses nothing: the bytes go to the next one.
    pub async fn read(self: Arc<Self>) -> Result<Option<Vec<u8>>, BridgeError> {
        // Not through `run`, which would go on reading after the caller gave up.
        self.read_next().await
    }

    /// Sends `bytes` and resolves when the transport has taken them. The bindings first poll this
    /// one microtask after the call, in call order, and writes go out in that order; a write
    /// cancelled before that poll is never sent. Awaiting each write bounds what is buffered; on a
    /// stalled link, writes nobody awaits are bounded only by the caller.
    pub async fn write(self: Arc<Self>, bytes: Vec<u8>) -> Result<(), BridgeError> {
        // Not through `run`, whose tasks the runtime may start in any order.
        self.write_all(bytes).await
    }

    /// Ends the tunnel. Pending reads and writes fail with `Unreachable`.
    pub async fn close(self: Arc<Self>) {
        run(async move { self.shut_down().await }).await
    }
}
