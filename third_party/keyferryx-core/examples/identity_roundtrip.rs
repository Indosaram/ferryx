//! Broker-only demonstration. Persist the printed recipient's device ID separately.
use keyferryx_core::identity::{load_for_broker, DeviceId, KeyringStore, MemoryStore};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let argument = std::env::args().nth(1);
    if argument.as_deref() == Some("--memory") {
        let identity = load_for_broker(&MemoryStore::default(), DeviceId::new())?;
        println!("{}", identity.recipient());
    } else {
        // A stable public UUID supplied by the broker is required for reloads.
        let device: DeviceId = argument
            .ok_or("usage: identity_roundtrip <device-uuid> | --memory")?
            .parse()?;
        let identity = load_for_broker(&KeyringStore, device)?;
        println!("{}", identity.recipient());
    }
    Ok(())
}
