//! Remote desktop share operations as the gateway's `remote-desktop/share/*` routes carry them:
//! binary `ferryx-rd-proto` bodies on the wire, JSON for the daemon's clients.

use ferryx_daemon_client::daemon::protocol::{RdShareOp, RdShareScope};
use ferryx_rd_proto::{
    CodecError, ShareGrantIssueRequest, ShareGrantIssueResponse, ShareGrantListRequest,
    ShareGrantListResponse, ShareGrantRedeemRequest, ShareGrantRedeemResponse,
    ShareGrantRevokeRequest, ShareGrantRevokeResponse, ShareScope, WireCodec, MAX_TICKET_TTL_SECS,
};
use serde_json::{json, Value};

/// The last path segment of the route that serves `op`.
pub fn action(op: &RdShareOp) -> &'static str {
    match op {
        RdShareOp::Issue { .. } => "issue",
        RdShareOp::List => "list",
        RdShareOp::Revoke { .. } => "revoke",
        RdShareOp::Redeem { .. } => "redeem",
    }
}

fn wire_scope(scope: RdShareScope) -> ShareScope {
    match scope {
        RdShareScope::Watch => ShareScope::Watch,
        RdShareScope::Control => ShareScope::Control,
    }
}

fn scope(scope: ShareScope) -> RdShareScope {
    match scope {
        ShareScope::Watch => RdShareScope::Watch,
        ShareScope::Control => RdShareScope::Control,
    }
}

/// The request body of `op`, or why its values cannot be sent.
pub fn encode(op: &RdShareOp) -> Result<Vec<u8>, CodecError> {
    match op {
        RdShareOp::Issue {
            label,
            scope,
            ttl_secs,
        } => ShareGrantIssueRequest {
            label: label.clone(),
            scope: wire_scope(*scope),
            ttl_secs: *ttl_secs,
        }
        .encode(),
        RdShareOp::List => ShareGrantListRequest {}.encode(),
        RdShareOp::Revoke { grant_id } => ShareGrantRevokeRequest {
            grant_id: grant_id.clone(),
        }
        .encode(),
        RdShareOp::Redeem { grant_id, ticket } => ShareGrantRedeemRequest {
            grant_id: grant_id.clone(),
            ticket: ticket.clone(),
        }
        .encode(),
    }
}

/// The answer to `op` as JSON.
pub fn decode(op: &RdShareOp, body: &[u8]) -> Result<Value, CodecError> {
    Ok(match op {
        RdShareOp::Issue { .. } => {
            let issued = ShareGrantIssueResponse::decode(body)?;
            let ticket_ttl = u64::from(issued.ttl_secs).min(MAX_TICKET_TTL_SECS);
            json!({
                "grantId": issued.grant_id,
                "scope": scope(issued.scope),
                "issuedAtUnix": issued.issued_at_unix,
                "expiresAtUnix": issued.expires_at_unix,
                "ticket": issued.ticket,
                "ticketExpiresAtUnix": issued.issued_at_unix.saturating_add(ticket_ttl),
            })
        }
        RdShareOp::List => {
            let listed = ShareGrantListResponse::decode(body)?;
            let shares: Vec<Value> = listed
                .grants
                .into_iter()
                .map(|grant| {
                    json!({
                        "grantId": grant.grant_id,
                        "scope": scope(grant.scope),
                        "label": grant.label,
                        "issuedAtUnix": grant.issued_at_unix,
                        "expiresAtUnix": grant.expires_at_unix,
                        "joined": grant.active,
                    })
                })
                .collect();
            json!({ "shares": shares })
        }
        RdShareOp::Revoke { grant_id } => json!({
            "grantId": grant_id,
            "revoked": ShareGrantRevokeResponse::decode(body)?.revoked,
        }),
        RdShareOp::Redeem { grant_id, .. } => {
            let redeemed = ShareGrantRedeemResponse::decode(body)?;
            json!({
                "grantId": grant_id,
                "scope": scope(redeemed.scope),
                "expiresAtUnix": redeemed.expires_at_unix,
            })
        }
    })
}
