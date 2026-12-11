//! The account attach client: every new attach path runs one handshake here before any gateway
//! plaintext exists, so anything in between - the relay above all - carries ciphertext only.

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::crypto::{AttachError, AttachInitiator, SecureStream, WebSocketByteStream};
use crate::identity::AttachIdentity;

/// Completes the attach handshake on an already-open tunnel socket and returns the only stream
/// that carries this session's bytes in the clear.
pub async fn attach_opaque_session<S>(
    stream: tokio_tungstenite::WebSocketStream<S>,
    identity: &AttachIdentity,
    machine_attach_public_key: &str,
    machine_id: &str,
    session_id: &str,
    enrollment_epoch: &str,
) -> Result<SecureStream<WebSocketByteStream<S>>, AttachError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let private = STANDARD
        .decode(&identity.private_key)
        .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
    let private: [u8; 32] = private
        .try_into()
        .map_err(|_| AttachError::HandshakeFailed("client attach key length".into()))?;
    let initiator = AttachInitiator::new(
        &private,
        machine_attach_public_key,
        machine_id,
        session_id,
        enrollment_epoch,
    )?;
    let (secure, _) = initiator.connect(WebSocketByteStream::new(stream)).await?;
    Ok(secure)
}
