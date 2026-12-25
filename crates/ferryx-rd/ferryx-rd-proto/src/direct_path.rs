//! Direct media path upgrade for sessions whose datagrams start on a tunnel.
//!
//! A session that reaches its host through a byte tunnel (an SSH `rd-bridge`, a relay or any
//! loopback pump) already holds authenticated session keys, so the tunnel only has to carry the
//! signaling: the client offers the addresses of a fresh UDP socket, the host punches its own
//! stateful firewall toward them and answers with its addresses, and the client probes each host
//! address with authenticated `Ping` datagrams carrying [`DirectPathProbe`]. The host moves its
//! media to the first address an authenticated probe arrives from and reports the choice with
//! [`DirectPathSwitch`]; the client falls back to the tunnel when nothing authenticated arrives
//! on the direct path. Control and every datagram stay sealed with the session keys, so the
//! direct path needs no further trust than the tunnel that negotiated it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::{
    codec::{push_u16, push_u64, Decoder},
    CodecError, WireCodec,
};

/// Most addresses one side may advertise.
pub const MAX_DIRECT_PATH_CANDIDATES: usize = 8;

const FAMILY_V4: u8 = 4;
const FAMILY_V6: u8 = 6;

/// Addresses one side can be reached at for one upgrade attempt (`token`).
///
/// Sent client to host as `DirectPathOffer` (the client's direct socket) and host to client as
/// `DirectPathCandidates` (the host's media socket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectPathCandidates {
    pub token: u64,
    pub candidates: Vec<SocketAddr>,
}

impl WireCodec for DirectPathCandidates {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        if self.candidates.len() > MAX_DIRECT_PATH_CANDIDATES {
            return Err(CodecError::LengthLimit {
                field: "direct path candidate count",
                actual: self.candidates.len(),
                max: MAX_DIRECT_PATH_CANDIDATES,
            });
        }
        let mut output = Vec::with_capacity(9 + self.candidates.len() * 19);
        push_u64(&mut output, self.token);
        output.push(self.candidates.len() as u8);
        for candidate in &self.candidates {
            match candidate.ip() {
                IpAddr::V4(ip) => {
                    output.push(FAMILY_V4);
                    output.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    output.push(FAMILY_V6);
                    output.extend_from_slice(&ip.octets());
                }
            }
            push_u16(&mut output, candidate.port());
        }
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let token = decoder.u64("direct path token")?;
        let count = decoder.u8("direct path candidate count")? as usize;
        if count > MAX_DIRECT_PATH_CANDIDATES {
            return Err(CodecError::LengthLimit {
                field: "direct path candidate count",
                actual: count,
                max: MAX_DIRECT_PATH_CANDIDATES,
            });
        }
        let mut candidates = Vec::with_capacity(count);
        for _ in 0..count {
            let ip = match decoder.u8("direct path address family")? {
                FAMILY_V4 => {
                    let bytes: [u8; 4] = decoder
                        .take(4, "direct path IPv4 address")?
                        .try_into()
                        .expect("four bytes");
                    IpAddr::V4(Ipv4Addr::from(bytes))
                }
                FAMILY_V6 => {
                    let bytes: [u8; 16] = decoder
                        .take(16, "direct path IPv6 address")?
                        .try_into()
                        .expect("sixteen bytes");
                    IpAddr::V6(Ipv6Addr::from(bytes))
                }
                value => {
                    return Err(CodecError::InvalidValue {
                        field: "direct path address family",
                        value: u64::from(value),
                    })
                }
            };
            let port = decoder.u16("direct path port")?;
            candidates.push(SocketAddr::new(ip, port));
        }
        decoder.finish("direct path candidates")?;
        Ok(Self { token, candidates })
    }
}

/// The host's path decision for upgrade `token`, or the client's request to return.
///
/// Host to client with `direct: true`: media now goes to the client's direct socket, and
/// `candidate_index` names the host candidate the winning probe was sent to. Client to host with
/// `direct: false`: nothing authenticated arrived on the direct path, so media must return to the
/// tunnel endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPathSwitch {
    pub token: u64,
    pub direct: bool,
    pub candidate_index: u8,
}

impl DirectPathSwitch {
    pub const SIZE: usize = 10;
}

impl WireCodec for DirectPathSwitch {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::with_capacity(Self::SIZE);
        push_u64(&mut output, self.token);
        output.push(u8::from(self.direct));
        output.push(self.candidate_index);
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let token = decoder.u64("direct path token")?;
        let direct = match decoder.u8("direct path switch")? {
            0 => false,
            1 => true,
            value => {
                return Err(CodecError::InvalidValue {
                    field: "direct path switch",
                    value: u64::from(value),
                })
            }
        };
        let candidate_index = decoder.u8("direct path candidate index")?;
        decoder.finish("direct path switch")?;
        Ok(Self {
            token,
            direct,
            candidate_index,
        })
    }
}

/// Payload of the authenticated `Ping` datagram the client sends to each host candidate.
/// Registration pings have an empty payload, so the two never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPathProbe {
    pub token: u64,
    pub candidate_index: u8,
}

impl DirectPathProbe {
    pub const SIZE: usize = 9;
}

impl WireCodec for DirectPathProbe {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::with_capacity(Self::SIZE);
        push_u64(&mut output, self.token);
        output.push(self.candidate_index);
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let token = decoder.u64("direct path token")?;
        let candidate_index = decoder.u8("direct path candidate index")?;
        decoder.finish("direct path probe")?;
        Ok(Self {
            token,
            candidate_index,
        })
    }
}

/// Bytes of the random nonce that pairs an echo reply with its request.
pub const DIRECT_PATH_ECHO_NONCE_LEN: usize = 16;

const ECHO_REQUEST_MAGIC: &[u8; 8] = b"FXRDEREQ";
const ECHO_REPLY_MAGIC: &[u8; 8] = b"FXRDEREP";

/// Payload of the authenticated `Ping` datagram that measures one host candidate. Unlike a
/// [`DirectPathProbe`] it never moves media: the host only returns the nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectPathEchoRequest {
    pub token: u64,
    pub candidate_index: u8,
    pub nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN],
}

impl DirectPathEchoRequest {
    pub const SIZE: usize = ECHO_REQUEST_MAGIC.len() + 9 + DIRECT_PATH_ECHO_NONCE_LEN;

    pub fn encode(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(Self::SIZE);
        output.extend_from_slice(ECHO_REQUEST_MAGIC);
        push_u64(&mut output, self.token);
        output.push(self.candidate_index);
        output.extend_from_slice(&self.nonce);
        output
    }

    pub fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        echo_magic(&mut decoder, ECHO_REQUEST_MAGIC)?;
        let token = decoder.u64("direct path token")?;
        let candidate_index = decoder.u8("direct path candidate index")?;
        let nonce = echo_nonce(&mut decoder)?;
        decoder.finish("direct path echo request")?;
        Ok(Self {
            token,
            candidate_index,
            nonce,
        })
    }
}

/// The host's plaintext answer to a [`DirectPathEchoRequest`], sent from its media socket to the
/// address the request came from. It carries only the nonce, which was secret until now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectPathEchoReply {
    pub nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN],
}

impl DirectPathEchoReply {
    pub const SIZE: usize = ECHO_REPLY_MAGIC.len() + DIRECT_PATH_ECHO_NONCE_LEN;

    pub fn encode(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(Self::SIZE);
        output.extend_from_slice(ECHO_REPLY_MAGIC);
        output.extend_from_slice(&self.nonce);
        output
    }

    pub fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        echo_magic(&mut decoder, ECHO_REPLY_MAGIC)?;
        let nonce = echo_nonce(&mut decoder)?;
        decoder.finish("direct path echo reply")?;
        Ok(Self { nonce })
    }
}

fn echo_magic(decoder: &mut Decoder<'_>, expected: &[u8; 8]) -> Result<(), CodecError> {
    let found = decoder.u64("direct path echo magic")?;
    if found == u64::from_le_bytes(*expected) {
        Ok(())
    } else {
        Err(CodecError::InvalidValue {
            field: "direct path echo magic",
            value: found,
        })
    }
}

fn echo_nonce(decoder: &mut Decoder<'_>) -> Result<[u8; DIRECT_PATH_ECHO_NONCE_LEN], CodecError> {
    Ok(decoder
        .take(DIRECT_PATH_ECHO_NONCE_LEN, "direct path echo nonce")?
        .try_into()
        .expect("sixteen bytes"))
}

/// Plaintext datagram the host sends toward each offered client address before the client
/// probes, so a stateful host firewall admits the probes as replies. The client never
/// authenticates or interprets it.
pub const DIRECT_PATH_PUNCH: &[u8] = b"FXRDPNCH";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_round_trip_both_families() {
        let value = DirectPathCandidates {
            token: 0x0102_0304_0506_0708,
            candidates: vec![
                "192.168.55.191:19731".parse().unwrap(),
                "100.68.224.49:19731".parse().unwrap(),
                "[fd7a:115c:a1e0::1]:19731".parse().unwrap(),
            ],
        };
        let encoded = value.encode().unwrap();
        assert_eq!(DirectPathCandidates::decode(&encoded).unwrap(), value);
    }

    #[test]
    fn candidates_reject_oversize_unknown_family_and_trailing_bytes() {
        let too_many = DirectPathCandidates {
            token: 1,
            candidates: vec!["10.0.0.1:1".parse().unwrap(); MAX_DIRECT_PATH_CANDIDATES + 1],
        };
        assert!(matches!(
            too_many.encode(),
            Err(CodecError::LengthLimit { .. })
        ));
        let mut forged = 1_u64.to_le_bytes().to_vec();
        forged.push(MAX_DIRECT_PATH_CANDIDATES as u8 + 1);
        assert!(matches!(
            DirectPathCandidates::decode(&forged),
            Err(CodecError::LengthLimit { .. })
        ));
        let mut family = 1_u64.to_le_bytes().to_vec();
        family.extend_from_slice(&[1, 5, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            DirectPathCandidates::decode(&family),
            Err(CodecError::InvalidValue { .. })
        ));
        let mut trailing = DirectPathCandidates {
            token: 1,
            candidates: Vec::new(),
        }
        .encode()
        .unwrap();
        trailing.push(0);
        assert!(matches!(
            DirectPathCandidates::decode(&trailing),
            Err(CodecError::TrailingBytes { .. })
        ));
    }

    #[test]
    fn switch_and_probe_round_trip() {
        let switch = DirectPathSwitch {
            token: 9,
            direct: true,
            candidate_index: 2,
        };
        let encoded = switch.encode().unwrap();
        assert_eq!(encoded.len(), DirectPathSwitch::SIZE);
        assert_eq!(DirectPathSwitch::decode(&encoded).unwrap(), switch);
        let mut bad = encoded.clone();
        bad[8] = 2;
        assert!(matches!(
            DirectPathSwitch::decode(&bad),
            Err(CodecError::InvalidValue { .. })
        ));
        let probe = DirectPathProbe {
            token: 9,
            candidate_index: 1,
        };
        let encoded = probe.encode().unwrap();
        assert_eq!(encoded.len(), DirectPathProbe::SIZE);
        assert_eq!(DirectPathProbe::decode(&encoded).unwrap(), probe);
        assert!(DirectPathProbe::decode(&[]).is_err());
    }

    #[test]
    fn echo_request_and_reply_round_trip() {
        let request = DirectPathEchoRequest {
            token: 0x0102_0304_0506_0708,
            candidate_index: 7,
            nonce: [0xa5; DIRECT_PATH_ECHO_NONCE_LEN],
        };
        let encoded = request.encode();
        assert_eq!(encoded.len(), DirectPathEchoRequest::SIZE);
        assert_eq!(&encoded[..8], b"FXRDEREQ");
        assert_eq!(&encoded[8..16], &request.token.to_le_bytes());
        assert_eq!(DirectPathEchoRequest::decode(&encoded).unwrap(), request);
        let reply = DirectPathEchoReply {
            nonce: request.nonce,
        };
        let encoded = reply.encode();
        assert_eq!(encoded.len(), DirectPathEchoReply::SIZE);
        assert_eq!(&encoded[..8], b"FXRDEREP");
        assert_eq!(DirectPathEchoReply::decode(&encoded).unwrap(), reply);
    }

    #[test]
    fn echo_messages_reject_wrong_magic_truncation_and_trailing_bytes() {
        let request = DirectPathEchoRequest {
            token: 9,
            candidate_index: 1,
            nonce: [3; DIRECT_PATH_ECHO_NONCE_LEN],
        }
        .encode();
        let reply = DirectPathEchoReply {
            nonce: [3; DIRECT_PATH_ECHO_NONCE_LEN],
        }
        .encode();
        // Each message carries its own magic, so neither parses as the other.
        assert!(matches!(
            DirectPathEchoRequest::decode(&reply),
            Err(CodecError::InvalidValue { .. })
        ));
        assert!(matches!(
            DirectPathEchoReply::decode(&request),
            Err(CodecError::InvalidValue { .. })
        ));
        assert!(matches!(
            DirectPathEchoRequest::decode(&request[..request.len() - 1]),
            Err(CodecError::Truncated { .. })
        ));
        assert!(matches!(
            DirectPathEchoReply::decode(&reply[..23]),
            Err(CodecError::Truncated { .. })
        ));
        let mut long = request.clone();
        long.push(0);
        assert!(matches!(
            DirectPathEchoRequest::decode(&long),
            Err(CodecError::TrailingBytes { .. })
        ));
        let mut long = reply.clone();
        long.push(0);
        assert!(matches!(
            DirectPathEchoReply::decode(&long),
            Err(CodecError::TrailingBytes { .. })
        ));
        // A host that predates echoes cannot mistake one for a probe that moves media.
        assert!(DirectPathProbe::decode(&request).is_err());
    }
}
