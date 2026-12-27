use crate::error::AppError;

const UNTRUSTED_CERTIFICATE: &str =
    "The server's TLS certificate is not trusted, so Ferryx refused the connection";

/// Build a `rustls::ClientConfig` that asks the platform verifier, so user- and
/// enterprise-installed CAs work. Desktop keeps each library's native-root setup.
#[cfg(any(target_os = "ios", target_os = "android"))]
pub fn client_config() -> Result<rustls::ClientConfig, AppError> {
    use rustls_platform_verifier::BuilderVerifierExt;
    Ok(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| AppError::Network(format!("Failed to configure TLS versions: {e}")))?
        .with_platform_verifier()
        .map_err(|e| AppError::Network(format!("Failed to initialize platform TLS verifier: {e}")))?
        .with_no_client_auth(),
    )
}

/// Build an IMAP `RustlsConnector` using the platform verifier on iOS/Android
/// and native root certificates on desktop.
pub fn imap_connector() -> Result<rustls_connector::RustlsConnector, AppError> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        Ok(rustls_connector::RustlsConnector::from(client_config()?))
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        rustls_connector::RustlsConnector::new_with_native_certs()
            .map_err(|e| AppError::Network(format!("Failed to load system TLS certificates: {e}")))
    }
}

/// Build a `reqwest::ClientBuilder` configured with the platform verifier on iOS/Android
/// and the default roots on desktop.
pub fn http_client_builder() -> Result<reqwest::ClientBuilder, AppError> {
    let builder = reqwest::Client::builder();
    #[cfg(any(target_os = "ios", target_os = "android"))]
    let builder = builder.use_preconfigured_tls(client_config()?);
    Ok(builder)
}

/// The blocking counterpart of [`http_client_builder`].
pub fn http_blocking_client_builder() -> Result<reqwest::blocking::ClientBuilder, AppError> {
    let builder = reqwest::blocking::Client::builder();
    #[cfg(any(target_os = "ios", target_os = "android"))]
    let builder = builder.use_preconfigured_tls(client_config()?);
    Ok(builder)
}

/// Error code for a loopback server whose certificate no longer matches the account's pin.
pub const CERTIFICATE_CHANGED: &str = "MAIL_CERTIFICATE_CHANGED";

/// Whether `host` names this machine. Only such a server may have a pinned certificate
/// (Proton Bridge); every other server is verified against the system trust store.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn pin_not_allowed() -> AppError {
    AppError::Validation(
        "A pinned certificate is allowed only for a mail server on this device".to_string(),
    )
}

/// Resolve a loopback server, refusing any name or address that leaves this machine.
pub(crate) fn loopback_addresses(
    host: &str,
    port: u16,
) -> Result<Vec<std::net::SocketAddr>, AppError> {
    use std::net::ToSocketAddrs;
    if !is_loopback_host(host) {
        return Err(pin_not_allowed());
    }
    let bare = host.trim().trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<_> = (bare, port)
        .to_socket_addrs()
        .map_err(|e| AppError::Network(format!("DNS resolution failed for {host}:{port}: {e}")))?
        .collect();
    if addresses.is_empty() || addresses.iter().any(|a| !a.ip().is_loopback()) {
        return Err(pin_not_allowed());
    }
    Ok(addresses)
}

/// The SHA-256 fingerprint of a DER certificate as colon-separated upper-case hex.
pub fn certificate_fingerprint(der: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The canonical form of a user-confirmed fingerprint, or `None` if it is not a SHA-256 one.
pub fn normalize_fingerprint(raw: &str) -> Option<String> {
    let hex: String = raw.trim().chars().filter(|c| *c != ':').collect();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let pairs: Vec<String> = (0..32)
        .map(|i| hex[i * 2..i * 2 + 2].to_ascii_uppercase())
        .collect();
    Some(pairs.join(":"))
}

fn certificate_changed() -> AppError {
    AppError::Network(format!(
        "{CERTIFICATE_CHANGED}: the server's certificate no longer matches the pinned one, so Ferryx refused the connection"
    ))
}

/// Refuse a presented certificate that is not the pinned one.
pub(crate) fn check_pin(der: &[u8], pin: &str) -> Result<(), AppError> {
    if normalize_fingerprint(pin).as_deref() == Some(certificate_fingerprint(der).as_str()) {
        Ok(())
    } else {
        Err(certificate_changed())
    }
}

/// Accepts the pinned certificate only, whatever its issuer or names. The handshake
/// signature is still verified, so presenting a copy of the certificate is not enough.
/// Without a pin it accepts any certificate, which is used only to read the fingerprint.
#[derive(Debug)]
struct PinnedVerifier {
    pin: Option<String>,
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if let Some(pin) = &self.pin {
            if check_pin(end_entity.as_ref(), pin).is_err() {
                return Err(rustls::Error::General(CERTIFICATE_CHANGED.to_string()));
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A client configuration for a loopback server: pinned, or accepting any certificate
/// when `pin` is `None` so its fingerprint can be shown before anything is sent.
pub(crate) fn loopback_client_config(
    host: &str,
    pin: Option<&str>,
) -> Result<rustls::ClientConfig, AppError> {
    if !is_loopback_host(host) {
        return Err(pin_not_allowed());
    }
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let verifier = PinnedVerifier {
        pin: pin.map(str::to_string),
        provider: provider.clone(),
    };
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| AppError::Network(format!("Failed to configure TLS versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
        .with_no_client_auth())
}

/// The IMAP connector for one server: [`imap_connector`] unless a pin applies.
pub(crate) fn imap_connector_for(
    host: &str,
    pin: Option<&str>,
) -> Result<rustls_connector::RustlsConnector, AppError> {
    match pin {
        Some(pin) => Ok(rustls_connector::RustlsConnector::from(
            loopback_client_config(host, Some(pin))?,
        )),
        None => imap_connector(),
    }
}

/// Map a connection failure to a network error, saying so plainly when the server's
/// certificate was refused.
pub fn network_error(error: &(dyn std::error::Error + 'static)) -> AppError {
    let mut current = Some(error);
    while let Some(cause) = current {
        match cause.downcast_ref::<rustls::Error>() {
            Some(rustls::Error::InvalidCertificate(reason)) => {
                return AppError::Network(format!("{UNTRUSTED_CERTIFICATE} ({reason:?})"));
            }
            Some(rustls::Error::General(code)) if code == CERTIFICATE_CHANGED => {
                return certificate_changed();
            }
            _ => {}
        }
        // `io::Error::source` skips the error it wraps, which is where rustls puts its own.
        current = match cause.downcast_ref::<std::io::Error>() {
            Some(io) => io
                .get_ref()
                .map(|inner| inner as &(dyn std::error::Error + 'static)),
            None => cause.source(),
        };
    }
    AppError::Network(error.to_string())
}

/// Initialize `rustls-platform-verifier` on Android. Must run before the first TLS
/// connection.
///
/// # Safety
///
/// `raw_vm` must be the process `JavaVM` and `raw_context` a live global reference to an
/// `android.content.Context`, as `ndk_context::android_context` returns them. The
/// reference stays owned by the caller.
#[cfg(target_os = "android")]
pub unsafe fn init_android_tls(
    raw_vm: *mut std::ffi::c_void,
    raw_context: *mut std::ffi::c_void,
) -> Result<(), String> {
    // SAFETY: the caller passes the process JavaVM.
    let vm = unsafe { jni::JavaVM::from_raw(raw_vm.cast()) };
    vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        // SAFETY: the caller keeps the global reference alive; `JObject` does not delete it.
        let context = unsafe { jni::objects::JObject::from_raw(env, raw_context.cast()) };
        rustls_platform_verifier::android::init_with_env(env, context)
    })
    .map_err(|e| format!("rustls-platform-verifier android init failed: {e}"))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::UNTRUSTED_CERTIFICATE;
    use crate::error::AppError;
    use crate::imap_client::ImapClient;
    use crate::models::account::Encryption;

    /// A loopback TLS server whose certificate no system store trusts.
    fn self_signed_server() -> (u16, JoinHandle<()>) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rustls::pki_types::CertificateDer::from(
            include_bytes!("imap_review_fixtures/localhost.der").to_vec(),
        );
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("imap_review_fixtures/localhost-key.der").to_vec(),
        );
        let config = std::sync::Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key.into())
                .expect("valid TLS server config"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept client");
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let mut conn = rustls::ServerConnection::new(config).unwrap();
            // A client that refuses the certificate aborts here. The SMTP one compares its pin
            // after EHLO, so the greeting and one reply follow for whoever gets that far.
            if conn.complete_io(&mut socket).is_ok() {
                let mut stream = rustls::Stream::new(&mut conn, &mut socket);
                let _ = stream.write_all(b"220 localhost\r\n");
                let _ = stream.read(&mut [0; 256]);
                let _ = stream.write_all(b"250 localhost\r\n");
            }
        });
        (port, server)
    }

    fn assert_certificate_refusal(error: AppError) {
        match error {
            AppError::Network(message) => assert!(
                message.starts_with(UNTRUSTED_CERTIFICATE),
                "unexpected message: {message}"
            ),
            other => panic!("expected a network error, got {other:?}"),
        }
    }

    #[test]
    fn imap_refuses_a_self_signed_server_with_a_certificate_error() {
        let (port, server) = self_signed_server();
        let result = ImapClient::connect("localhost", port, &Encryption::Tls, "user", "pass");
        assert_certificate_refusal(result.err().expect("self-signed server must be refused"));
        server.join().unwrap();
    }

    #[test]
    fn smtp_refuses_a_self_signed_server_with_a_certificate_error() {
        let (port, server) = self_signed_server();
        let result = crate::smtp_client::test_connection(
            "localhost",
            port,
            &Encryption::Tls,
            "user",
            "pass",
            false,
        );
        assert_certificate_refusal(result.expect_err("self-signed server must be refused"));
        server.join().unwrap();
    }

    const OTHER_PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn assert_changed(error: AppError) {
        match error {
            AppError::Network(message) => assert!(
                message.starts_with(super::CERTIFICATE_CHANGED),
                "unexpected message: {message}"
            ),
            other => panic!("expected a network error, got {other:?}"),
        }
    }

    #[test]
    fn imap_refuses_a_certificate_that_is_not_the_pinned_one() {
        let (port, server) = self_signed_server();
        let result = ImapClient::connect_pinned(
            "localhost",
            port,
            &Encryption::Tls,
            "user",
            "pass",
            Some(OTHER_PIN),
        );
        assert_changed(result.err().expect("changed certificate must be refused"));
        server.join().unwrap();
    }

    #[test]
    fn smtp_refuses_a_certificate_that_is_not_the_pinned_one() {
        let (port, server) = self_signed_server();
        let result = crate::smtp_client::test_connection_pinned(
            "localhost",
            port,
            &Encryption::Tls,
            "user",
            "pass",
            Some(OTHER_PIN),
        );
        assert_changed(result.expect_err("changed certificate must be refused"));
        server.join().unwrap();
    }

    #[test]
    fn the_probe_reports_the_fingerprint_that_pinning_accepts() {
        let (port, server) = self_signed_server();
        let fingerprint =
            crate::imap_client::peer_certificate_sha256("localhost", port, &Encryption::Tls)
                .expect("fingerprint");
        server.join().unwrap();
        let der = include_bytes!("imap_review_fixtures/localhost.der");
        assert_eq!(fingerprint, super::certificate_fingerprint(der));
        super::check_pin(der, &fingerprint).expect("the confirmed certificate is accepted");
    }

    #[test]
    fn a_server_elsewhere_can_never_use_a_pin() {
        for host in [
            "mail.example.com",
            "192.168.0.10",
            "8.8.8.8",
            "localhost.example.com",
        ] {
            assert!(!super::is_loopback_host(host), "{host}");
            let result = ImapClient::connect_pinned(
                host,
                993,
                &Encryption::Tls,
                "user",
                "pass",
                Some(OTHER_PIN),
            );
            assert!(matches!(result, Err(AppError::Validation(_))), "{host}");
            let result = crate::smtp_client::test_connection_pinned(
                host,
                465,
                &Encryption::Tls,
                "user",
                "pass",
                Some(OTHER_PIN),
            );
            assert!(matches!(result, Err(AppError::Validation(_))), "{host}");
        }
        for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
            assert!(super::is_loopback_host(host), "{host}");
        }
    }
}
