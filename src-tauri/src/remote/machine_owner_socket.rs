//! Thin `src-tauri` re-export of [`ferryx_daemon::remote::machine_owner_socket`] plus its
//! unit tests.

pub use ferryx_daemon::remote::server::machine_owner_socket::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    axum::{
        body::to_bytes,
        http::{header, StatusCode},
    },
    futures_util::StreamExt,
    std::time::Duration,
    tokio_tungstenite::tungstenite::{
        client::IntoClientRequest, handshake::derive_accept_key,
    },
};

#[cfg(test)]
#[path = "machine_owner_socket_tests.rs"]
mod tests;
