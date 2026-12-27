//! The remote core below the gateway: the multiplexed encrypted tunnel, the attach session split,
//! the machine rejection type and the self-contained wire and viewer helpers. `ferryx`'s `remote`
//! re-exports these modules.

pub mod account_grants;
pub mod account_protocol;
pub mod approval_receipts;
pub mod attach_client;
pub mod attach_crypto;
pub mod attached_via;
pub mod auth;
pub mod axum_ws;
pub mod billing;
pub mod browser_security;
pub mod browser_sync;
pub mod companion_state;
pub mod design_mode;
pub mod device_key;
pub mod direct_lease;
pub mod endpoint_hints;
pub mod enroll_client;
pub mod gateway_targets;
pub mod home_relay;
pub mod install_keys;
pub mod local_hostname;
pub mod machine_error;
pub mod machine_http;
pub mod offer_sink;
pub mod origin;
pub mod peer_record;
pub mod push_seal;
pub mod relay_forward;
pub mod relay_mux;
pub mod relay_protocol;
pub mod relay_routes;
pub mod relay_url;
pub mod resume_pipe;
pub mod sealed_offer;
pub mod security_settings;
pub mod session_transport;
pub mod ssh_account;
pub mod state;
pub mod supervisor_lease;
pub mod sync_gate;
pub mod tcp_keepalive;
pub mod terminal_wire;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod viewer_outbox;

/// Installs the process-wide rustls `CryptoProvider`.
///
/// rustls 0.23 only infers a provider when the crate features name exactly one of `ring` and
/// `aws-lc-rs` and `custom-provider` is off; otherwise `from_crate_features()` returns `None`
/// and the first handshake panics instead of returning an error. The shipped daemon hit that
/// panic on every relay reconnect (`relayConnected=false`, 213 occurrences in `daemon.log` on
/// 2026-12-04), so the supervisor lease could never be queried. Feature resolution there
/// depended on the whole dependency graph and is not reproducible from this tree alone, so
/// instead of relying on it, the provider is installed once at process start; every later TLS
/// use — relay client, relay server, paired-host QUIC — then resolves deterministically.
///
/// Safe to call more than once and from any thread: rustls ignores a lost install race.
pub fn install_crypto_provider() {
    // Both providers can be compiled in at once (quinn enables rustls-ring, the relay enables
    // rustls-acme), so the features alone cannot answer this. Ring is the repo's single
    // provider everywhere else: `relay_tls::crypto_provider()` builds ring configs by hand.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_process_default_crypto_provider_is_installed() {
        // This is the exact call that panicked on every relay reconnect: it resolves the
        // process-default provider and aborts when the crate features are ambiguous. A test
        // that only checked `get_default()` would pass while the client path still panicked,
        // so build a real client config through the default-provider constructor.
        super::install_crypto_provider();
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_some(),
            "the process default CryptoProvider must be installed"
        );
        let roots = rustls::RootCertStore::empty();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        assert!(
            config.alpn_protocols.is_empty(),
            "a freshly built client config carries no ALPN"
        );
    }
}
