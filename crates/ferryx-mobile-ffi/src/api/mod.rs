//! The functions JavaScript calls. Each one is a thin call into a core module of this crate; the
//! Tauri commands of `mobile/src-tauri` are the same thin calls for the webview.
//!
//! JavaScript polls an exported future on its own thread, so everything that may block or wait
//! runs through [`crate::runtime`], also the calls that only take a lock.

mod car;
mod mail;
mod proxies;
mod push;
mod tunnel;

pub use car::*;
pub use mail::*;
pub use proxies::*;
pub use push::*;
pub use tunnel::*;

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use zeroize::Zeroizing;

use crate::runtime;

/// A queue in front of a JavaScript listener, which hears the events in order. A call into
/// JavaScript waits for its thread, and that may be busy, suspended or gone after a reload: the
/// core module that sends an event must not wait with it.
struct EventQueue(UnboundedSender<String>);

impl EventQueue {
    fn new(deliver: impl Fn(String) + Send + 'static) -> Self {
        let (sender, mut events) = unbounded_channel();
        runtime::spawn_blocking(move || {
            while let Some(event) = events.blocking_recv() {
                deliver(event);
            }
        });
        Self(sender)
    }

    /// `false` once the listener is gone.
    fn send(&self, event: String) -> bool {
        self.0.send(event).is_ok()
    }
}

/// Why two keys did not agree on a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum KeyAgreementError {
    #[error("an X25519 key must be 32 bytes")]
    InvalidKey,
    #[error("the public key is a low-order point")]
    LowOrderPoint,
}

/// X25519 for the crypto port of the shared client core: Hermes has no WebCrypto. The base point
/// (9) as `public_key` gives the public half of `private_key`. An all-zero result is refused, as
/// WebCrypto refuses it.
#[uniffi::export]
pub fn x25519(private_key: Vec<u8>, public_key: Vec<u8>) -> Result<Vec<u8>, KeyAgreementError> {
    let private_key = Zeroizing::new(private_key);
    let key = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).map_err(|_| KeyAgreementError::InvalidKey);
    let private_key = x25519_dalek::StaticSecret::from(key(&private_key)?);
    let shared = private_key.diffie_hellman(&key(&public_key)?.into());
    if shared.was_contributory() {
        Ok(shared.as_bytes().to_vec())
    } else {
        Err(KeyAgreementError::LowOrderPoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn a_listener_that_does_not_answer_holds_no_sender_up() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (heard, order) = std::sync::mpsc::channel();
        let queue = EventQueue::new(move |event| {
            blocked.recv().expect("release");
            heard.send(event).expect("heard");
        });
        // Sent from this thread while the listener is stuck in its first call.
        for event in ["a", "b", "c"] {
            assert!(queue.send(event.to_string()));
        }
        assert!(order.try_recv().is_err());
        for _ in 0..3 {
            release.send(()).expect("listener");
        }
        assert_eq!(order.iter().take(3).collect::<String>(), "abc");
    }

    /// The vector of RFC 7748, section 6.1.
    #[test]
    fn x25519_matches_its_vector_and_refuses_unusable_keys() {
        let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let bob_public = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let mut base_point = vec![0u8; 32];
        base_point[0] = 9;
        assert_eq!(
            x25519(alice.clone(), base_point),
            Ok(hex(
                "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
            ))
        );
        assert_eq!(
            x25519(alice.clone(), bob_public),
            Ok(hex(
                "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
            ))
        );
        assert_eq!(
            x25519(alice.clone(), vec![0; 32]),
            Err(KeyAgreementError::LowOrderPoint)
        );
        assert_eq!(
            x25519(alice, vec![9; 31]),
            Err(KeyAgreementError::InvalidKey)
        );
    }
}
