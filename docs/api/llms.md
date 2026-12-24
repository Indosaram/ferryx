# Ferryx remote gateway

The remote gateway is the HTTP and WebSocket server a Ferryx host runs so that paired
clients can reach it: the remote web and phone client, and other Ferryx machines paired to
this one. It serves terminals, workspaces and worktrees, agent control, reference chat,
the remote browser, push registration and machine-to-machine operations.

- A started gateway always listens on loopback. Network exposure is off by default; a LAN or
  Tailscale listener, or the relay tunnel, is added only when the owner turns it on.
- The gateway never binds `0.0.0.0`.
- Remote endpoints take workspace ids and worktree slugs, never host paths.

Machine-readable companions on the same gateway, both unauthenticated and `GET` only:

- `GET /llms.txt` - this document (`text/markdown; charset=utf-8`).
- `GET /api/help` - JSON catalog of every route: `{ "version", "routes": [{ "method",
  "path", "auth", "description" }] }`. `version` is the gateway API version, the same value
  `GET /api/v1/capabilities` reports as `apiVersion`.

## Authentication

### Device bearer

Almost every route needs a device token in the `Authorization` header:

```
Authorization: Bearer <device token>
```

A device token never travels in a URL. A device has an access scope (`mirror` or
`machine`) and a permission (`view` or `control`); many routes refuse a mirror or view-only
device with `403`.

Token lifetime:

- Absolute lifetime 90 days; a device unused for 30 days expires.
- An expired token is refused with `401` and code `TOKEN_EXPIRED`.
- Inside the last 7 days, a successful `GET /api/v1/capabilities` or
  `POST /api/v1/socket-ticket` answers a replacement token in the
  `x-ferryx-rotated-token` response header. The presented token keeps working until its own
  expiry, so a client that misses the header loses nothing.

### Pairing (PIN and QR)

1. The owner opens pairing on the desktop, which shows a 6-digit PIN. A PIN is valid for
   60 seconds (a machine-scope pairing code for 10 minutes).
2. The client calls `POST /api/v1/pair/exchange` with
   `{ "code", "deviceName", "installationId"?, "attachPublicKey"? }`.
3. On success the answer is `{ "token", "device", "machineId", "displayName" }` with
   `Cache-Control: no-store`. Store the token; it is the device bearer.

Failures: `400 INVALID_PIN` and `401 PIN_EXPIRED`, both as
`{ "code", "message", "details": { "remainingAttempts" } }`. Each source may fail 5 times
and all sources together 50 times while the budget window is open; after that the exchange
answers `429` with code `PAIRING_RATE_LIMITED`.

The endpoint hints a host publishes for a pairing client (relay URL, pinned machine attach
public key, at most one tailnet, one `.local` and two LAN origins) are kept small enough to
fit a pairing QR code. A direct route is only a hint: the client must still complete the
attach handshake against the pinned attach key.

### Socket tickets (WebSockets)

A browser WebSocket cannot send headers, so sockets use a short-lived ticket:

1. `POST /api/v1/socket-ticket` with the bearer and `{ "target": "<socket path>" }`.
2. The answer is `{ "ticket", "expiresAt" }`.
3. Open the socket with `?ticket=<ticket>`.

A ticket is single-use, names exactly one socket path, expires after 30 seconds, and at most
256 may be pending (`429` beyond that). A presented ticket must be valid on its own; the
gateway does not fall back to another credential. Socket routes also accept the
`Authorization` header from clients that can send one.

### Loopback browser session

On the loopback listener only, a trusted local caller can mint a one-time web-login ticket
(`POST /api/v1/web-login/ticket`, bearer only, valid 60 seconds). The ticket reaches the
browser only in a URL fragment (`/__ferryx/web#ticket=...`); the bootstrap page trades it
with a `POST` for an `HttpOnly; SameSite=Strict` session cookie. A session idles out after
1 hour and ends after 12 hours. Cookie requests must come from a loopback peer with a
literal loopback `Host`; writes and WebSocket upgrades also need a loopback `Origin` and the
`X-Ferryx-Csrf` header. A bearer header always wins over the cookie.

### Attach channel

`GET /api/v1/attach` upgrades to a WebSocket that runs a Noise
`IK_25519_ChaChaPoly_BLAKE2s` handshake against the machine attach key; frames are at most
65519 bytes. It carries the paired end-to-end channel and is not authenticated by a bearer.

### CORS

Only `/api/v1/*` (minus health and the push registration routes) answers cross-origin
requests, and only for allowlisted origins: the gateway's own origin, the relay origin and
saved host origins. Credentials are never allowed. `/llms.txt` and `/api/help` are
same-origin only.

## Endpoint catalog

`GET /api/help` is the complete, authoritative list. Areas:

| Area | Paths |
|------|-------|
| Discovery | `/llms.txt`, `/api/help`, `/api/v1/health`, `/api/v1/capabilities` |
| Pairing and devices | `/api/v1/pair/exchange`, `/api/v1/devices...`, `/api/v1/socket-ticket`, `/api/v1/web-login/...`, `/__ferryx/web...` |
| Terminals and sessions | `/api/v1/sessions...`, `/api/v1/terminal/{sessionId}`, `/api/v1/terminal/preferences`, `/api/v1/events` |
| Workspaces and worktrees | `/api/v1/workspace/...`, `/api/v1/worktrees/...`, `/api/v1/fs/...`, `/api/v1/github/pr/...` |
| Agents | `/api/v1/agent-control/...`, `/api/v1/agent-history/...`, `/api/v1/agent-accounts...`, `/api/v1/approvals/issue` |
| Supervisor | `/api/v1/supervisor...`, `/api/v1/fleet/sessions` |
| Chat | `/api/v1/reference-chat/...` |
| Browser | `/api/v1/browser/...` |
| Machine channels | `/api/v1/attach`, `/api/v1/direct/offer`, `/api/v1/exec/stream`, `/api/v1/tunnel/tcp`, `/api/v1/tunnel/ssh`, `/api/v1/cloud/socket`, `/api/v1/workspace/dag` |
| Vault | `/api/v1/vault/...` |
| Push, mail, voice, misc | `/api/v1/push/...` (and legacy `/api/push/...`), `/api/v1/mail/...`, `/api/v1/voice/...`, `/api/v1/resources`, `/api/v1/resources/processes`, `/api/v1/resources/processes/kill`, `/api/v1/themes...`, `/api/v1/device-logs` |
| Remote desktop (feature build) | `/api/v1/remote-desktop/pair`, `/api/v1/remote-desktop/stream` |

`auth` values in `/api/help`:

- `none` - no credential.
- `device` - device bearer (on loopback, the browser session cookie also works where the
  route accepts it).
- `ticket` - WebSocket; a socket ticket in `?ticket=`, or the bearer header.
- `login-ticket` - the one-time web-login ticket.
- `loopback-cookie` - the loopback browser session cookie.
- `attach-key` - the Noise attach handshake.

## Terminal WebSocket

```
GET /api/v1/terminal/{sessionId}?ticket=<ticket>[&daemonEpoch=<n>][&afterSequence=<n>]
```

Query parameters:

| Name | Meaning |
|------|---------|
| `ticket` | Socket ticket minted for exactly this path. |
| `render` | `grid` asks for rendered grid frames instead of raw terminal bytes. |
| `cols`, `rows` | Grid geometry, at most 512 x 256 (mirror devices only). |
| `daemonEpoch` | Daemon incarnation the client expects. Required for machine devices; a missing one is refused `STALE_EPOCH`. |
| `afterSequence` | Resume: replay output after this sequence number. |
| `takeover` | `1` displaces a reserved foreign input holder instead of being refused `CONTROL_CONFLICT`. |
| `inputAck` | `1` asks for sequenced input acknowledgements (`inputAckV1`). |

Admission:

- A mirror device may attach only the session focused on the desktop; any other session is
  refused `403`, and the socket closes when desktop focus moves away.
- A machine device needs `control` permission, must send `daemonEpoch`, and may not use a
  host-scoped id (`<hostId>::<sessionId>`) or `cols`/`rows`.

Binary messages: one WebSocket binary message is one frame:

```
ESC ] 777 ; ferryx ; <metadata JSON> BEL [ESC c] <terminal bytes>
```

Metadata is `{ "kind", "sequence"?, "requestedAfterSequence"?, "availableFromSequence"?,
"startSequence"?, "endSequence"? }`; sequence numbers are decimal strings. `kind` is
`output`, `replay`, `replayGap`, `history` or `historyEnd`. Metadata is at most 16 KiB and a
frame at most 1 MiB.

ReplayGap: each session's output lives in a 512 KiB ring buffer with monotonic sequence
numbers. When `afterSequence` names output the buffer no longer holds, the frame is
`replayGap`, carries `requestedAfterSequence` and `availableFromSequence`, and starts with
`ESC c`: the client resets its screen and continues from `availableFromSequence`. Track the
last `sequence` you received and pass it as `afterSequence` on reconnect, together with the
`daemonEpoch` from `GET /api/v1/capabilities`.

Deferred history: a replay larger than the socket's 1 MiB output budget is never refused.
The replay frame carries only its newest part as a `replayGap`, led by the terminal modes
the dropped part set, and the `attached` message says `"deferredHistory": true`. A client
that sends `{ "type": "historyBackfill", "generation" }` then receives the whole history in
frames of kind `history`, the last one `historyEnd`, each with `startSequence` and
`endSequence` and no `ESC c`. They go out only while no live output is waiting, so live
`output` frames keep arriving between them. To rebuild, reset and replay the history, then
the output received after the replay. A client that never asks keeps the tail.

Text messages are JSON control messages tagged by `type`:

- Client: `remoteWrite`, `remoteResize`, `resize`, `signal`, `ping`, `scroll`,
  `acknowledgeAgentOutcome`, `historyBackfill`.
- Server: `remoteStatus`, `pong`, `error`, `inputAck`, `inputReset`.

## Errors

Machine routes answer the error envelope with `Cache-Control: no-store`:

```json
{ "error": { "code": "NOT_FOUND", "message": "...", "retryable": false,
             "requestId": "...", "details": {} } }
```

- `code` is the stable machine value; match on it, never on `message`.
- `retryable` is true for `TIMEOUT`, `HOST_UNAVAILABLE`, `MACHINE_SERVICE_UNAVAILABLE`,
  `RATE_LIMITED` and `CAPACITY_EXCEEDED`.
- Pairing failures use the flat shape `{ "code", "message", "details" }`.
- Some older routes answer a status with a plain-text body.
- An unknown `/api/...` path is `404 NOT_FOUND`; a known path with the wrong method is
  `405 METHOD_NOT_ALLOWED`.
- `OPERATION_OUTCOME_UNKNOWN` must not be retried automatically.

## Limits

| Limit | Value |
|-------|-------|
| Most JSON request bodies | 64 KiB |
| Socket ticket | single-use, 30 s, 256 pending |
| Pairing PIN | 6 digits, 60 s; 5 failures per source, 50 overall |
| Web-login ticket / session | 60 s / 1 h idle, 12 h absolute |
| Terminal grid geometry | 512 columns x 256 rows |
| Terminal frame | 1 MiB, metadata 16 KiB |
| Terminal output ring buffer | 512 KiB per session |
| Attach frame | 65519 bytes |
