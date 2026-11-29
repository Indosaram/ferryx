//! age X25519 multi-recipient encryption. Plaintext output is zeroized on drop.
use std::io::{Read, Write};

use zeroize::Zeroizing;

use crate::identity::Identity;

/// Opaque failures prevent key material from entering diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("age encryption failed")]
    Encrypt,
    #[error("age decryption failed")]
    Decrypt,
}

/// Encrypts a blob for all named recipients using age's authenticated format.
///
/// # Errors
/// Returns `Encrypt` for empty recipients or an age encryption failure.
pub fn encrypt(
    plaintext: &[u8],
    recipients: &[age::x25519::Recipient],
) -> Result<Vec<u8>, CryptoError> {
    let encryptor = age::Encryptor::with_recipients(
        recipients
            .iter()
            .map(|recipient| -> &dyn age::Recipient { recipient }),
    )
    .map_err(|_| CryptoError::Encrypt)?;
    let mut ciphertext = Vec::new();
    let mut writer = encryptor
        .wrap_output(&mut ciphertext)
        .map_err(|_| CryptoError::Encrypt)?;
    writer
        .write_all(plaintext)
        .map_err(|_| CryptoError::Encrypt)?;
    writer.finish().map_err(|_| CryptoError::Encrypt)?;
    Ok(ciphertext)
}

/// Decrypts into a buffer wiped on drop, including on partial-read failures.
///
/// # Errors
/// Returns `Decrypt` for malformed, tampered, or non-recipient ciphertext.
pub fn decrypt(ciphertext: &[u8], identity: &Identity) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let decryptor = age::Decryptor::new(ciphertext).map_err(|_| CryptoError::Decrypt)?;
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity.age as &dyn age::Identity))
        .map_err(|_| CryptoError::Decrypt)?;
    let mut plaintext = Zeroizing::new(Vec::new());
    reader
        .read_to_end(&mut plaintext)
        .map_err(|_| CryptoError::Decrypt)?;
    Ok(plaintext)
}

#[cfg(test)]
#[path = "../tests/crypto/mod.rs"]
mod tests;
