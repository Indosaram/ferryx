# Remote Lease Threat Model (task 20 / N3)

## Scope

Relay-carried sealed remote vault leases (`vaultRemoteLeaseV1`) for task 20.

## Capability and transport

- `vaultRemoteLeaseV1` is advertised only when both sides support it. Peers without it fail with `VAULT_REMOTE_UNSUPPORTED` before any secret payload is built or sent.
- Remote lease request/response/grant/revoke travel only over the existing E2E attach/paired channel. E2E is required.
- `VaultLeaseGrantV1` carries a sealed payload bound to the remote machine attach X25519 key and lease AAD. It is not a bearer token.

## Authorization boundary

- Remote `exec` authorizes on `lease_id` after the sealed grant is unsealed into remote broker memory. The sealed payload is the capability: possession of an unsealed grant in broker memory means the master issued it for that remote machine and lease.
- On Unix, the agent surface is protected by same-UID peer verification and per-boot transport token hello. On Windows loopback, the transport token is the local gate; token file ACL hardening is required (N2) and must be validated on Windows.
- `lease_id` is UUIDv4 and not a network bearer outside the local broker boundary; it is meaningful only to a broker that already holds the unsealed grant.
- Residual risk: any local same-user process that can reach the protected agent surface and present required local auth can attempt exec for known live lease IDs. This is same-user boundary risk, not remote-relay risk.

## Secret handling

- Secret values are unsealed only in remote broker memory (`Zeroizing`/zeroizing grant fields) and never written to remote disk or logs.
- Revocation (`VaultRevokeV1`) must invalidate grants immediately on receipt.
- `Purpose::Http` is refused for remote delivery (`HTTP_EXECUTED_ON_MASTER_ONLY`).

## Prompt injection / requester-controlled data

- `reason` is requester-controlled. It must be length-bounded, control-character sanitized, and rendered as requester-supplied text in owner presence prompts. It must not be treated as trusted prompt structure.

## Audit

- Remote lease issue/deny decisions should emit audit events with stable event kinds and redacted detail (no secret, no raw sealed payload, no token). Missing audit coverage is a known gap until N5 wiring is complete.

## Verification status

- Source-grounded only. No cargo/bun runtime verification was executed in this environment.
