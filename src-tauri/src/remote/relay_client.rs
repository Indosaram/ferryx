//! Re-export of [`ferryx_remote_relay_client`].

pub use ferryx_remote_relay_client::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::auth::MachineIdentity;
    use crate::remote::protocol::{HomeRelayState, HomeRoute};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::{oneshot, watch};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message;

    const WAIT: Duration = Duration::from_secs(20);

    fn test_identity() -> MachineIdentity {
        use base64::Engine;
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        MachineIdentity {
            machine_id: "test-machine".into(),
            display_name: "test".into(),
            public_key: base64::engine::general_purpose::STANDARD
                .encode(key.verifying_key().to_bytes()),
            private_key: base64::engine::general_purpose::STANDARD.encode(key.to_bytes()),
        }
    }

    mod home_relay_client_moves;
}
