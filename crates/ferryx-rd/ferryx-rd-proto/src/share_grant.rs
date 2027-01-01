//! Time-limited share grants: issue, redeem, list and revoke. Integers are big-endian.

use crate::{
    codec::{push_str_u16_be, push_str_u8, push_u32_be, push_u64_be, usize_to_u8, Decoder},
    control::decode_bool,
    CodecError, WireCodec,
};

pub const MAX_SHARE_LABEL_BYTES: usize = 128;
pub const MAX_SHARE_GRANT_ID_BYTES: usize = u8::MAX as usize;
pub const MAX_SHARE_TICKET_BYTES: usize = u16::MAX as usize;
pub const MAX_SHARE_TTL_SECS: u32 = 86_400;
/// The longest a join ticket stays redeemable, however long its grant lasts.
pub const MAX_TICKET_TTL_SECS: u64 = 600;
/// Most grants one list response carries.
pub const MAX_GRANTS: usize = 64;

/// What the holder of a share grant may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ShareScope {
    /// See the screen only.
    Watch = 0,
    /// See the screen and send input.
    Control = 1,
}

impl ShareScope {
    pub fn from_u8(value: u8) -> Result<Self, CodecError> {
        match value {
            0 => Ok(Self::Watch),
            1 => Ok(Self::Control),
            value => Err(CodecError::InvalidTag {
                field: "share scope",
                value,
            }),
        }
    }
}

fn push_grant_id(output: &mut Vec<u8>, grant_id: &str) -> Result<(), CodecError> {
    push_str_u8(output, grant_id, "share grant ID", MAX_SHARE_GRANT_ID_BYTES)
}

fn decode_grant_id(decoder: &mut Decoder<'_>) -> Result<String, CodecError> {
    decoder.str_u8("share grant ID", MAX_SHARE_GRANT_ID_BYTES)
}

fn push_label(output: &mut Vec<u8>, label: &str) -> Result<(), CodecError> {
    push_str_u8(output, label, "share grant label", MAX_SHARE_LABEL_BYTES)
}

fn decode_label(decoder: &mut Decoder<'_>) -> Result<String, CodecError> {
    decoder.str_u8("share grant label", MAX_SHARE_LABEL_BYTES)
}

fn push_ticket(output: &mut Vec<u8>, ticket: &str) -> Result<(), CodecError> {
    push_str_u16_be(output, ticket, "share ticket", MAX_SHARE_TICKET_BYTES)
}

fn decode_ticket(decoder: &mut Decoder<'_>) -> Result<String, CodecError> {
    decoder.str_u16_be("share ticket", MAX_SHARE_TICKET_BYTES)
}

fn checked_ttl(ttl_secs: u32) -> Result<u32, CodecError> {
    if (1..=MAX_SHARE_TTL_SECS).contains(&ttl_secs) {
        Ok(ttl_secs)
    } else {
        Err(CodecError::InvalidValue {
            field: "share grant TTL",
            value: u64::from(ttl_secs),
        })
    }
}

fn push_ttl(output: &mut Vec<u8>, ttl_secs: u32) -> Result<(), CodecError> {
    push_u32_be(output, checked_ttl(ttl_secs)?);
    Ok(())
}

fn decode_ttl(decoder: &mut Decoder<'_>) -> Result<u32, CodecError> {
    checked_ttl(decoder.u32_be("share grant TTL")?)
}

fn checked_grant_count(count: usize) -> Result<usize, CodecError> {
    if count > MAX_GRANTS {
        return Err(CodecError::LengthLimit {
            field: "share grant list",
            actual: count,
            max: MAX_GRANTS,
        });
    }
    Ok(count)
}

/// Asks the host for a new grant that ends after `ttl_secs` (1 to [`MAX_SHARE_TTL_SECS`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantIssueRequest {
    pub label: String,
    pub scope: ShareScope,
    pub ttl_secs: u32,
}

impl WireCodec for ShareGrantIssueRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        push_label(&mut output, &self.label)?;
        output.push(self.scope as u8);
        push_ttl(&mut output, self.ttl_secs)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let label = decode_label(&mut decoder)?;
        let scope = ShareScope::from_u8(decoder.u8("share scope")?)?;
        let ttl_secs = decode_ttl(&mut decoder)?;
        decoder.finish("share grant issue request")?;
        Ok(Self {
            label,
            scope,
            ttl_secs,
        })
    }
}

/// The issued grant and the ticket that redeems it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantIssueResponse {
    pub grant_id: String,
    pub scope: ShareScope,
    pub ttl_secs: u32,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub ticket: String,
}

impl WireCodec for ShareGrantIssueResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        push_grant_id(&mut output, &self.grant_id)?;
        output.push(self.scope as u8);
        push_ttl(&mut output, self.ttl_secs)?;
        push_u64_be(&mut output, self.issued_at_unix);
        push_u64_be(&mut output, self.expires_at_unix);
        push_ticket(&mut output, &self.ticket)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let grant_id = decode_grant_id(&mut decoder)?;
        let scope = ShareScope::from_u8(decoder.u8("share scope")?)?;
        let ttl_secs = decode_ttl(&mut decoder)?;
        let issued_at_unix = decoder.u64_be("share grant issue time")?;
        let expires_at_unix = decoder.u64_be("share grant expiry time")?;
        let ticket = decode_ticket(&mut decoder)?;
        decoder.finish("share grant issue response")?;
        Ok(Self {
            grant_id,
            scope,
            ttl_secs,
            issued_at_unix,
            expires_at_unix,
            ticket,
        })
    }
}

/// Exchanges a ticket for the access its grant gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantRedeemRequest {
    pub grant_id: String,
    pub ticket: String,
}

impl WireCodec for ShareGrantRedeemRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        push_grant_id(&mut output, &self.grant_id)?;
        push_ticket(&mut output, &self.ticket)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let grant_id = decode_grant_id(&mut decoder)?;
        let ticket = decode_ticket(&mut decoder)?;
        decoder.finish("share grant redeem request")?;
        Ok(Self { grant_id, ticket })
    }
}

/// The access a redeemed ticket gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareGrantRedeemResponse {
    pub scope: ShareScope,
    pub expires_at_unix: u64,
}

impl WireCodec for ShareGrantRedeemResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = vec![self.scope as u8];
        push_u64_be(&mut output, self.expires_at_unix);
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let scope = ShareScope::from_u8(decoder.u8("share scope")?)?;
        let expires_at_unix = decoder.u64_be("share grant expiry time")?;
        decoder.finish("share grant redeem response")?;
        Ok(Self {
            scope,
            expires_at_unix,
        })
    }
}

/// Asks for every grant the host holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShareGrantListRequest {}

impl WireCodec for ShareGrantListRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        Ok(Vec::new())
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        Decoder::new(input).finish("share grant list request")?;
        Ok(Self {})
    }
}

/// One grant in a [`ShareGrantListResponse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantSummary {
    pub grant_id: String,
    pub scope: ShareScope,
    pub label: String,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub active: bool,
}

impl ShareGrantSummary {
    fn encode_into(&self, output: &mut Vec<u8>) -> Result<(), CodecError> {
        push_grant_id(output, &self.grant_id)?;
        output.push(self.scope as u8);
        push_label(output, &self.label)?;
        push_u64_be(output, self.issued_at_unix);
        push_u64_be(output, self.expires_at_unix);
        output.push(u8::from(self.active));
        Ok(())
    }

    fn decode_from(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            grant_id: decode_grant_id(decoder)?,
            scope: ShareScope::from_u8(decoder.u8("share scope")?)?,
            label: decode_label(decoder)?,
            issued_at_unix: decoder.u64_be("share grant issue time")?,
            expires_at_unix: decoder.u64_be("share grant expiry time")?,
            active: decode_bool(decoder, "share grant active")?,
        })
    }
}

impl WireCodec for ShareGrantSummary {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        self.encode_into(&mut output)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let value = Self::decode_from(&mut decoder)?;
        decoder.finish("share grant summary")?;
        Ok(value)
    }
}

/// Up to [`MAX_GRANTS`] grants behind a `u8` count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantListResponse {
    pub grants: Vec<ShareGrantSummary>,
}

impl WireCodec for ShareGrantListResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let count = checked_grant_count(self.grants.len())?;
        let mut output = vec![usize_to_u8(count, "share grant list")?];
        for grant in &self.grants {
            grant.encode_into(&mut output)?;
        }
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let count = checked_grant_count(decoder.u8("share grant list")? as usize)?;
        let mut grants = Vec::with_capacity(count);
        for _ in 0..count {
            grants.push(ShareGrantSummary::decode_from(&mut decoder)?);
        }
        decoder.finish("share grant list response")?;
        Ok(Self { grants })
    }
}

/// Ends a grant before it expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareGrantRevokeRequest {
    pub grant_id: String,
}

impl WireCodec for ShareGrantRevokeRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        push_grant_id(&mut output, &self.grant_id)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let grant_id = decode_grant_id(&mut decoder)?;
        decoder.finish("share grant revoke request")?;
        Ok(Self { grant_id })
    }
}

/// Whether the grant existed and is now revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareGrantRevokeResponse {
    pub revoked: bool,
}

impl WireCodec for ShareGrantRevokeResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        Ok(vec![u8::from(self.revoked)])
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let revoked = decode_bool(&mut decoder, "share grant revoked")?;
        decoder.finish("share grant revoke response")?;
        Ok(Self { revoked })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::assert_exact_codec;

    fn summary(active: bool) -> ShareGrantSummary {
        ShareGrantSummary {
            grant_id: "grant-1".into(),
            scope: ShareScope::Control,
            label: "회의실".into(),
            issued_at_unix: 1_800_000_000,
            expires_at_unix: 1_800_003_600,
            active,
        }
    }

    fn issue_request(ttl_secs: u32) -> ShareGrantIssueRequest {
        ShareGrantIssueRequest {
            label: "ab".into(),
            scope: ShareScope::Control,
            ttl_secs,
        }
    }

    fn issue_response(ttl_secs: u32) -> ShareGrantIssueResponse {
        ShareGrantIssueResponse {
            grant_id: "g".repeat(MAX_SHARE_GRANT_ID_BYTES),
            scope: ShareScope::Watch,
            ttl_secs,
            issued_at_unix: 1_800_000_000,
            expires_at_unix: u64::MAX,
            ticket: "t".repeat(300),
        }
    }

    #[test]
    fn share_grant_messages_round_trip() {
        assert_exact_codec(&issue_request(1));
        assert_exact_codec(&issue_request(MAX_SHARE_TTL_SECS));
        assert_exact_codec(&issue_response(600));
        assert_exact_codec(&ShareGrantRedeemRequest {
            grant_id: "grant-1".into(),
            ticket: "ticket".into(),
        });
        assert_exact_codec(&ShareGrantRedeemResponse {
            scope: ShareScope::Watch,
            expires_at_unix: 1_800_003_600,
        });
        assert_exact_codec(&ShareGrantListRequest {});
        assert_exact_codec(&summary(true));
        assert_exact_codec(&ShareGrantListResponse { grants: vec![] });
        assert_exact_codec(&ShareGrantListResponse {
            grants: vec![summary(true), summary(false)],
        });
        assert_exact_codec(&ShareGrantRevokeRequest {
            grant_id: "grant-1".into(),
        });
        assert_exact_codec(&ShareGrantRevokeResponse { revoked: true });
        assert_exact_codec(&ShareGrantRevokeResponse { revoked: false });
    }

    #[test]
    fn share_grant_integers_are_big_endian() {
        assert_eq!(
            issue_request(0x0001_0203).encode().unwrap(),
            [2, b'a', b'b', 1, 0, 1, 2, 3]
        );
        let redeem = ShareGrantRedeemRequest {
            grant_id: "g".into(),
            ticket: "t".repeat(0x0102),
        };
        assert_eq!(redeem.encode().unwrap()[..5], [1, b'g', 1, 2, b't']);
    }

    #[test]
    fn ttl_outside_one_second_to_one_day_is_rejected() {
        for ttl_secs in [0, MAX_SHARE_TTL_SECS + 1] {
            let error = CodecError::InvalidValue {
                field: "share grant TTL",
                value: u64::from(ttl_secs),
            };
            assert_eq!(issue_request(ttl_secs).encode().unwrap_err(), error);
            assert_eq!(issue_response(ttl_secs).encode().unwrap_err(), error);

            let mut request = issue_request(1).encode().unwrap();
            let ttl_at = request.len() - 4;
            request[ttl_at..].copy_from_slice(&ttl_secs.to_be_bytes());
            assert_eq!(ShareGrantIssueRequest::decode(&request).unwrap_err(), error);

            let mut response = issue_response(1).encode().unwrap();
            let ttl_at = 1 + MAX_SHARE_GRANT_ID_BYTES + 1;
            response[ttl_at..ttl_at + 4].copy_from_slice(&ttl_secs.to_be_bytes());
            assert_eq!(
                ShareGrantIssueResponse::decode(&response).unwrap_err(),
                error
            );
        }
    }

    #[test]
    fn unknown_scope_is_an_invalid_tag() {
        let error = CodecError::InvalidTag {
            field: "share scope",
            value: 2,
        };
        assert_eq!(ShareScope::from_u8(2).unwrap_err(), error);
        assert_eq!(
            ShareGrantRedeemResponse::decode(&[2, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap_err(),
            error
        );
    }

    #[test]
    fn grant_list_is_bounded() {
        let mut list = ShareGrantListResponse {
            grants: vec![summary(true); MAX_GRANTS],
        };
        let mut wire = list.encode().unwrap();
        assert_eq!(ShareGrantListResponse::decode(&wire).unwrap(), list);

        let error = CodecError::LengthLimit {
            field: "share grant list",
            actual: MAX_GRANTS + 1,
            max: MAX_GRANTS,
        };
        wire[0] += 1;
        assert_eq!(ShareGrantListResponse::decode(&wire).unwrap_err(), error);
        list.grants.push(summary(true));
        assert_eq!(list.encode().unwrap_err(), error);
    }

    #[test]
    fn string_limits_hold_in_both_directions() {
        let mut request = issue_request(1);
        request.label = "a".repeat(MAX_SHARE_LABEL_BYTES);
        assert_exact_codec(&request);
        request.label.push('a');
        let error = CodecError::LengthLimit {
            field: "share grant label",
            actual: MAX_SHARE_LABEL_BYTES + 1,
            max: MAX_SHARE_LABEL_BYTES,
        };
        assert_eq!(request.encode().unwrap_err(), error);
        // The limit is checked before the missing bytes are.
        assert_eq!(
            ShareGrantIssueRequest::decode(&[MAX_SHARE_LABEL_BYTES as u8 + 1]).unwrap_err(),
            error
        );

        assert!(matches!(
            ShareGrantRevokeRequest {
                grant_id: "g".repeat(MAX_SHARE_GRANT_ID_BYTES + 1),
            }
            .encode(),
            Err(CodecError::LengthLimit { .. })
        ));
        assert!(matches!(
            ShareGrantRedeemRequest {
                grant_id: "g".into(),
                ticket: "t".repeat(MAX_SHARE_TICKET_BYTES + 1),
            }
            .encode(),
            Err(CodecError::LengthLimit { .. })
        ));
    }
}
