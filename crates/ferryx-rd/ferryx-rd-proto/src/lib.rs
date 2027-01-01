//! Pure codecs for the MahoRD version 3 wire protocol.
//!
//! This crate performs no I/O. It only converts validated protocol values to
//! and from their byte-exact wire representation and incrementally parses the
//! TCP length-prefix framing used by the transport layer.

mod agent_error;
mod audio_time;
mod codec;
mod control;
mod control_payloads;
mod cursor;
mod direct_path;
mod error;
mod fec;
mod framing;
mod handshake;
mod input;
mod input_batch;
pub use input_batch::*;
mod media;
mod packet;
mod pairing;
mod parity;
mod relay;
mod share_grant;
mod viewer_timing;

pub use agent_error::*;
pub use audio_time::*;
pub use control::*;
pub use cursor::*;
pub use direct_path::*;
pub use error::CodecError;
pub use fec::*;
pub use framing::*;
pub use handshake::*;
pub use input::*;
pub use media::*;
pub use packet::*;
pub use pairing::*;
pub use parity::*;
pub use relay::*;
pub use share_grant::*;
pub use viewer_timing::*;

/// A value with a complete version 3 wire encoding.
pub trait WireCodec: Sized {
    /// Encodes this value into its canonical wire representation.
    fn encode(&self) -> Result<Vec<u8>, CodecError>;

    /// Decodes one complete value from `input`.
    fn decode(input: &[u8]) -> Result<Self, CodecError>;
}
