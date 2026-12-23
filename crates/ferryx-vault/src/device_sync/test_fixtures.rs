//! Device fixtures shared by this module's tests and `ferryx`'s owner-IPC sync tests.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use tempfile::TempDir;

use super::{DevicePubkeys, VaultDeviceJoinV1};

pub struct Fixture {
    pub root: TempDir,
    pub identity: Identity,
    pub recipient: String,
    pub public: [u8; 32],
}

impl Fixture {
    pub fn pubkeys(&self) -> DevicePubkeys {
        DevicePubkeys::from_identity(&self.identity)
    }

    pub fn device_id(&self) -> String {
        self.identity.device_id().to_string()
    }
}

pub fn fixture(name: &str) -> Fixture {
    let root = tempfile::Builder::new()
        .prefix(&format!("ferryx-device-sync-{name}-"))
        .tempdir()
        .unwrap();
    let device = DeviceId::new();
    let store = MemoryStore::default();
    let identity = load_for_broker(&store, device).unwrap();
    let recipient = identity.recipient().to_string();
    let public = identity.verifying_key().to_bytes();
    Fixture {
        root,
        identity,
        recipient,
        public,
    }
}

pub fn join_for(fixture: &Fixture, nonce: &[u8; 32]) -> VaultDeviceJoinV1 {
    VaultDeviceJoinV1 {
        device_id: fixture.device_id(),
        x25519_recipient: fixture.recipient.clone(),
        ed25519_pub_b64: BASE64.encode(fixture.public),
        name: "test device".to_owned(),
        session_nonce_b64: BASE64.encode(nonce),
    }
}
