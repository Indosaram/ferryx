use openssl::hash::MessageDigest;
use openssl::pkcs12::Pkcs12;
use openssl::pkcs7::{Pkcs7, Pkcs7Flags};
use openssl::pkey::PKey;
use openssl::stack::Stack;
use openssl::symm::Cipher;
use openssl::x509::store::{X509Store, X509StoreBuilder};
use openssl::x509::{X509NameRef, X509Ref, X509};

use super::{ImportedIdentity, SmimeBackend, SmimeKeyScope};
use crate::error::MailFfiError;
use crate::ffi::crypto_api::{internal_err, validation_err, SmimeVerifyResult};

pub(super) static OPENSSL_BACKEND: OpenSslBackend = OpenSslBackend;

pub(super) struct OpenSslBackend;

fn x509_name_to_string(name: &X509NameRef) -> String {
    name.entries()
        .map(|entry| {
            let key = entry.object().nid().short_name().unwrap_or("??");
            let value = entry.data().to_string().unwrap_or_default();
            format!("{key}={value}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn extract_email(cert: &X509Ref) -> String {
    if let Some(email) = cert
        .subject_alt_names()
        .into_iter()
        .flatten()
        .find_map(|name| name.email().map(str::to_owned))
    {
        return email;
    }
    for nid in [
        openssl::nid::Nid::PKCS9_EMAILADDRESS,
        openssl::nid::Nid::COMMONNAME,
    ] {
        if let Some(value) = cert
            .subject_name()
            .entries_by_nid(nid)
            .next()
            .and_then(|entry| entry.data().to_string().ok())
        {
            if nid != openssl::nid::Nid::COMMONNAME || value.contains('@') {
                return value;
            }
        }
    }
    String::new()
}

/// Every address the certificate names: rfc822 subjectAltNames, then subject emailAddress.
fn certificate_addresses(cert: &X509Ref) -> Vec<String> {
    let mut addresses: Vec<String> = cert
        .subject_alt_names()
        .into_iter()
        .flatten()
        .filter_map(|name| name.email().map(str::to_owned))
        .collect();
    addresses.extend(
        cert.subject_name()
            .entries_by_nid(openssl::nid::Nid::PKCS9_EMAILADDRESS)
            .filter_map(|entry| entry.data().to_string().ok()),
    );
    addresses
}

/// CA bundles of the common Linux/BSD layouts, read when the platform loader found nothing.
#[cfg(not(target_os = "macos"))]
const FALLBACK_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/usr/local/share/certs/ca-root-nss.crt",
];
#[cfg(target_os = "macos")]
const FALLBACK_BUNDLES: &[&str] = &["/etc/ssl/cert.pem"];

/// How long loaded OS roots are reused before the store is read again.
const ROOTS_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The OS trust roots. Vendored OpenSSL's `set_default_paths` looks under its build prefix,
/// not the system store, so the roots come from the platform: the macOS keychain trust
/// settings (Security framework) or the Linux/BSD CA bundle and directory, honouring
/// `SSL_CERT_FILE`/`SSL_CERT_DIR`. Known bundle files are the fallback.
fn system_roots() -> Vec<X509> {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<X509>)>> =
        std::sync::Mutex::new(None);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((loaded, roots)) = cache.as_ref() {
        if loaded.elapsed() < ROOTS_TTL && !roots.is_empty() {
            return roots.clone();
        }
    }
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        log::debug!("[mail-ffi] S/MIME trust roots: {error}");
    }
    let mut roots: Vec<X509> = native
        .certs
        .iter()
        .filter_map(|der| X509::from_der(der.as_ref()).ok())
        .collect();
    if roots.is_empty() {
        for path in FALLBACK_BUNDLES {
            if let Ok(pem) = std::fs::read(path) {
                if let Ok(stack) = X509::stack_from_pem(&pem) {
                    roots.extend(stack);
                }
            }
        }
    }
    if roots.is_empty() {
        log::warn!("[mail-ffi] no OS trust roots found; S/MIME signatures will show as untrusted");
    }
    *cache = Some((std::time::Instant::now(), roots.clone()));
    roots
}

fn trust_store() -> Result<std::sync::Arc<X509Store>, openssl::error::ErrorStack> {
    static STORE_CACHE: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<X509Store>)>> =
        std::sync::Mutex::new(None);
    let mut cache = STORE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((built, store)) = cache.as_ref() {
        if built.elapsed() < ROOTS_TTL {
            return Ok(std::sync::Arc::clone(store));
        }
    }
    let mut builder = X509StoreBuilder::new()?;
    // OpenSSL's own defaults still apply (including SSL_CERT_FILE/SSL_CERT_DIR); where they
    // point nowhere this adds nothing.
    builder.set_default_paths()?;
    for root in system_roots() {
        // A root already present (e.g. via the default paths) is not an error worth failing on.
        let _ = builder.add_cert(root);
    }
    let store = std::sync::Arc::new(builder.build());
    *cache = Some((std::time::Instant::now(), std::sync::Arc::clone(&store)));
    Ok(store)
}

fn fingerprint(cert: &X509Ref) -> Result<String, MailFfiError> {
    cert.digest(MessageDigest::sha256())
        .map(|bytes| {
            bytes
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .map_err(|e| internal_err(format!("Failed to compute certificate fingerprint: {e}")))
}

fn parse_pkcs7(input: &str) -> Result<(Pkcs7, Option<Vec<u8>>), openssl::error::ErrorStack> {
    Pkcs7::from_smime(input.as_bytes())
        .or_else(|_| Pkcs7::from_pem(input.as_bytes()).map(|pkcs7| (pkcs7, None)))
        .or_else(|_| Pkcs7::from_der(input.as_bytes()).map(|pkcs7| (pkcs7, None)))
}

impl SmimeBackend for OpenSslBackend {
    fn import_pkcs12(
        &self,
        p12_der: &[u8],
        password: &str,
        _scope: SmimeKeyScope<'_>,
    ) -> Result<ImportedIdentity, MailFfiError> {
        let parsed = Pkcs12::from_der(p12_der)
            .map_err(|e| validation_err(format!("Failed to parse P12/PFX file: {e}")))?
            .parse2(password)
            .map_err(|e| validation_err(format!("Failed to decrypt P12/PFX: {e}")))?;
        let cert = parsed
            .cert
            .ok_or_else(|| validation_err("P12/PFX file does not contain a certificate"))?;
        let key = parsed
            .pkey
            .ok_or_else(|| validation_err("P12/PFX file does not contain a private key"))?;
        Ok(ImportedIdentity {
            cert_pem: String::from_utf8(
                cert.to_pem()
                    .map_err(|e| internal_err(format!("Failed to encode certificate PEM: {e}")))?,
            )
            .map_err(|e| internal_err(format!("Certificate PEM is not valid UTF-8: {e}")))?,
            key_pem: String::from_utf8(
                key.private_key_to_pem_pkcs8()
                    .map_err(|e| internal_err(format!("Failed to encode private key PEM: {e}")))?,
            )
            .map_err(|e| internal_err(format!("Private key PEM is not valid UTF-8: {e}")))?,
            email: extract_email(&cert),
            subject: x509_name_to_string(cert.subject_name()),
            issuer: x509_name_to_string(cert.issuer_name()),
            serial_number: cert
                .serial_number()
                .to_bn()
                .and_then(|bn| bn.to_hex_str())
                .map(|s| s.to_string())
                .unwrap_or_default(),
            fingerprint: fingerprint(&cert)?,
            not_before: cert.not_before().to_string(),
            not_after: cert.not_after().to_string(),
        })
    }

    fn sign(
        &self,
        cert_pem: &str,
        key_pem: &str,
        body: &str,
        _scope: SmimeKeyScope<'_>,
    ) -> Result<String, MailFfiError> {
        let cert = X509::from_pem(cert_pem.as_bytes())
            .map_err(|e| internal_err(format!("Failed to parse certificate: {e}")))?;
        let key = PKey::private_key_from_pem(key_pem.as_bytes())
            .map_err(|e| internal_err(format!("Failed to parse private key: {e}")))?;
        let certs =
            Stack::new().map_err(|e| internal_err(format!("Failed to create cert stack: {e}")))?;
        let flags = Pkcs7Flags::DETACHED | Pkcs7Flags::STREAM;
        let pkcs7 = Pkcs7::sign(&cert, &key, &certs, body.as_bytes(), flags)
            .map_err(|e| internal_err(format!("S/MIME signing failed: {e}")))?;
        String::from_utf8(
            pkcs7.to_smime(body.as_bytes(), flags).map_err(|e| {
                internal_err(format!("Failed to encode S/MIME signed message: {e}"))
            })?,
        )
        .map_err(|e| internal_err(format!("S/MIME output is not valid UTF-8: {e}")))
    }

    fn encrypt(
        &self,
        recipients: &[String],
        sender: Option<&str>,
        body: &str,
    ) -> Result<String, MailFfiError> {
        let mut certs =
            Stack::new().map_err(|e| internal_err(format!("Failed to create cert stack: {e}")))?;
        let mut fingerprints = Vec::new();
        for pem in recipients {
            let cert = X509::from_pem(pem.as_bytes())
                .map_err(|e| internal_err(format!("Failed to parse recipient certificate: {e}")))?;
            fingerprints.push(fingerprint(&cert)?);
            certs
                .push(cert)
                .map_err(|e| internal_err(format!("Failed to add cert to stack: {e}")))?;
        }
        if let Some(sender) = sender {
            if let Ok(cert) = X509::from_pem(sender.as_bytes()) {
                if fingerprint(&cert)
                    .map(|fp| !fingerprints.contains(&fp))
                    .unwrap_or(false)
                {
                    certs.push(cert).map_err(|e| {
                        internal_err(format!("Failed to add sender certificate: {e}"))
                    })?;
                }
            }
        }
        let flags = Pkcs7Flags::STREAM;
        let pkcs7 = Pkcs7::encrypt(&certs, body.as_bytes(), Cipher::aes_256_cbc(), flags)
            .map_err(|e| internal_err(format!("S/MIME encryption failed: {e}")))?;
        String::from_utf8(
            pkcs7.to_smime(body.as_bytes(), flags).map_err(|e| {
                internal_err(format!("Failed to encode S/MIME encrypted message: {e}"))
            })?,
        )
        .map_err(|e| internal_err(format!("S/MIME output is not valid UTF-8: {e}")))
    }

    fn decrypt(
        &self,
        cert_pem: &str,
        key_pem: &str,
        encrypted: &str,
        _scope: SmimeKeyScope<'_>,
    ) -> Result<String, MailFfiError> {
        let cert = X509::from_pem(cert_pem.as_bytes())
            .map_err(|e| internal_err(format!("Failed to parse certificate: {e}")))?;
        let key = PKey::private_key_from_pem(key_pem.as_bytes())
            .map_err(|e| internal_err(format!("Failed to parse private key: {e}")))?;
        let plaintext = parse_pkcs7(encrypted)
            .map_err(|e| internal_err(format!("Failed to parse S/MIME encrypted data: {e}")))?
            .0
            .decrypt(&key, &cert, Pkcs7Flags::empty())
            .map_err(|e| internal_err(format!("S/MIME decryption failed: {e}")))?;
        String::from_utf8(plaintext)
            .map_err(|e| internal_err(format!("Decrypted data is not valid UTF-8: {e}")))
    }

    fn certificate_fingerprint(&self, cert_pem: &str) -> Result<String, MailFfiError> {
        let cert = X509::from_pem(cert_pem.as_bytes())
            .map_err(|e| internal_err(format!("Failed to parse certificate: {e}")))?;
        fingerprint(&cert)
    }

    fn verify(&self, signed: &str) -> SmimeVerifyResult {
        let (pkcs7, detached_content) = match parse_pkcs7(signed) {
            Ok(value) => value,
            Err(error) => {
                return SmimeVerifyResult {
                    valid: false,
                    trusted: false,
                    signer_email: None,
                    signer_subject: Some(format!("Failed to parse S/MIME data: {error}")),
                    ..Default::default()
                }
            }
        };
        let store = match trust_store() {
            Ok(value) => value,
            Err(error) => {
                return SmimeVerifyResult {
                    valid: false,
                    trusted: false,
                    signer_email: None,
                    signer_subject: Some(format!("Failed to build X509 store: {error}")),
                    ..Default::default()
                }
            }
        };
        let certs = match Stack::new() {
            Ok(value) => value,
            Err(error) => {
                return SmimeVerifyResult {
                    valid: false,
                    trusted: false,
                    signer_email: None,
                    signer_subject: Some(format!("Failed to create cert stack: {error}")),
                    ..Default::default()
                }
            }
        };
        let mut output = Vec::new();
        let trusted = pkcs7
            .verify(
                &certs,
                &store,
                detached_content.as_deref(),
                Some(&mut output),
                Pkcs7Flags::empty(),
            )
            .is_ok();
        let mut signer_email = None;
        let mut signer_subject = None;
        let mut signer_addresses = Vec::new();
        if let Ok(signers) = pkcs7.signers(&certs, Pkcs7Flags::empty()) {
            if let Some(cert) = signers.iter().next() {
                signer_email = Some(extract_email(cert));
                signer_subject = Some(x509_name_to_string(cert.subject_name()));
                signer_addresses = certificate_addresses(cert);
            }
        }
        let valid = trusted
            || pkcs7
                .verify(
                    &certs,
                    &store,
                    detached_content.as_deref(),
                    Some(&mut output),
                    Pkcs7Flags::NOVERIFY,
                )
                .is_ok();
        if valid && !trusted {
            signer_subject =
                signer_subject.map(|subject| format!("{subject} (certificate not trusted)"));
        }
        SmimeVerifyResult {
            valid,
            trusted,
            signer_email,
            signer_subject,
            signer_matches_from: false,
            signer_addresses,
        }
    }
}
