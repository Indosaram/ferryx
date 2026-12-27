#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

/// Mirrors the `remote` module tree these tests were inline in, so `super::` paths and the
/// re-exec test filters resolve unchanged.
#[path = "."]
mod remote {
    pub use crate::remote_support::remote::*;

    #[cfg(unix)]
    #[path = "remote_tests.rs"]
    mod tests;
    mod relay_e2e_unit_tests;
    #[cfg(unix)]
    mod dag_paired_tests;
    mod machine_agent_state_tests;
    mod machine_grant_admission_tests;
    mod machine_dag_paired_tests;
    #[cfg(unix)]
    mod cloud_socket_forward_tests;
    mod exec_api_tests;
    mod tcp_forward_tests;

    #[path = "."]
    pub mod relay_client {
        pub use ferryx_daemon::remote::relay_client::*;

        #[path = "."]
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

            #[path = "home_relay_client_moves.rs"]
            mod home_relay_client_moves;
        }
    }

    #[path = "."]
    pub mod server {
        pub use crate::remote_support::server::*;

        #[cfg(unix)]
        #[path = "../../../../src-tauri/tests/support/machine_input_cancellation.rs"]
        pub mod machine_input_cancellation_tests;
    }
}
