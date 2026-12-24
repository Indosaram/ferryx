# Direct peer path (P2P) and direct trust

> Status: the direct path with manual pins ships in v2026.10.11.1. Moving live relay
> streams onto a direct route when it comes up, account-attested auto-trust, and the
> Direct/Relay route chip in the machine list ship in v2026.1107.2 and later (including
> v2026.1213.1 and v2026.1216.1), as does pinning the account public key at enrollment.
> The `ferryx-cli direct` group (`status`, `probe`, `nat`) and NAT classification ship in
> v2026.1216.1.
> Verification: an end-to-end v1 direct connection between two real machines was measured on
> 2026-12-15 (see "End-to-end direct connection between two machines" in the
> [verification table](#verification-status)).
> The QUIC offer v2 (LAN, NAT and IPv6 candidates), the WebRTC path for the mobile app and
> mobile webview, and the web route chip with relay fallback are not released yet and have not
> been measured on real machines.
> Relay-side performance work and the per-item rollback live in
> [relay-performance.md](relay-performance.md).

## What it is

Paired machines normally carry all traffic through the relay. The direct path lets
two paired machines talk over a peer-to-peer QUIC connection instead. The relay is
still used for signaling (offer/answer), but it is **untrusted**.

## Relay first, then direct

A paired session always starts on the relay, so it works immediately. In the
background the client tries the direct path for that host. When a direct route comes
up, live terminal streams that are still on the relay move onto it (make-before-break:
the direct stream is attached before the relay one is closed, within a 10 s budget;
one attempt per route epoch). If the direct route drops, new attaches fall back to
the relay. The desktop machine list shows the current route of each paired host as a
`Direct` or `Relay` chip; an older daemon that does not report routes shows no chip.

A direct route must be about as fast as the relay to be used. Before live traffic moves, both
are timed with mux pings, and the direct route is refused when its median round trip is above
both 1.25 times the relay's and the relay's plus 10 ms. A refusal is counted as the failure
`slowerThanRelay` and backs off like any other failed attempt.

When this machine changes network, the client notices within about 2 s by asking the OS which
source address it would use (no packet is sent), and redials instead of waiting for the old
connection to time out.

An account-enrolled host only admits direct offers while it holds a valid signed
account lease, so a suspended or over-limit account stays on the relay.

## Trust model

- A peer's public key is **never** learned from the relay, an offer, or an answer.
  Offers are verified only against a key held in the local trust store.
- Each machine keeps its own pinned keys in `<data>/remote/direct-trust.json`, next
  to `identity.json`. `<data>` follows `FERRYX_DATA_DIR`, or the platform default
  (`%LOCALAPPDATA%\Ferryx` on Windows, `~/.ferryx` elsewhere). The file is version 2
  (`peers: {id: {key, source: "manual"|"account", epoch?}}` plus `revoked` tombstones);
  version 1 files are still read (their pins count as manual) and rewritten as v2.
- Keys enter the store in exactly two ways:
  - **Manual**: `ferryx direct-trust provision` (below).
  - **Account-attested (automatic)**: when both machines are enrolled with an account and
    belong to the **same owner** (same user, or same team `org:<id>`), a trust miss makes
    the machine fetch the peer's record from `GET /api/account/v1/machines/{id}/peer-record`
    on its own account origin. The request is signed with the machine's enrolled identity
    key; the account answers only callers of the same owner (401 without valid machine
    auth, 403 cross-owner, 404 unknown). The record is signed under the domain
    `ferryx-account-direct-peer-v1`, expires after 24 h, and is verified against the
    account public key (below). The host additionally requires a
    valid account lease and pins only when the record's `ownerKey` equals its own lease
    owner. Failures are logged, briefly negative-cached on the host, and the pair stays on
    the relay.
- Precedence: a manual pin always wins over an account key; an account key may only change
  for a strictly newer enrollment epoch; `revoke` tombstones the machine id so it is never
  auto-repinned until you `provision` it manually again.
- **Account public key**: `FERRYX_RELAY_ACCOUNT_PUBLIC_KEY` wins when set. Otherwise the
  machine pins the key from `GET /api/account/v1/public-key` on its account origin at
  enrollment (or on first use for machines enrolled earlier) into
  `<data>/remote/account-public-key.json`. The pin is bound to that origin and is never
  replaced by a different key from the same origin; delete the file to re-pin after a
  deliberate key rotation. Re-enrolling with another origin ignores the old pin.
- **Shared trust root caveat**: in production the account service runs inside
  `ferryx-relay`, so the account signing key is not independent of the relay host. Whoever
  controls that host's account key can attest a key for any machine of the owner. If that is
  not acceptable, pin manually (manual pins win) or opt out.
- **Opt-out**: `FERRYX_DIRECT_AUTO_TRUST=0` (also `false`/`off`/`no`) disables
  account-attested pinning on that machine, on either side. Default is on.
- A missing pin, an unreadable store, or a corrupt store means "not trusted". The
  connection stays on the relay and the failure is logged, never raised as an error
  to the user flow.

## Exchanging keys manually

Needed only for machines that are not enrolled with the same account owner, or when
auto-trust is disabled. Run on **each** machine, then carry the output to the other machine out of band (for
example, copy it over an existing terminal session you already trust):

```
ferryx direct-trust identity
```

This prints one JSON line with only the public half of the existing machine
identity. It never rotates the identity and never prints the private key:

```
{"machineId":"<id>","publicKey":"<base64 ed25519 public key>","attachPublicKey":"<base64 x25519 public key>","gatewayPort":43821}
```

`attachPublicKey` is the static key the daemon's Noise IK attach responder presents, and
`gatewayPort` is the loopback port its gateway binds. A desktop that reaches this machine over
SSH reads both through the probe and admits the daemon only after the Noise IK handshake over
the forwarded port proves that key for this `machineId`. `direct-trust provision` still takes
only `machineId` and `publicKey`.

When the probe finds no `ferryx-cli` there, or one too old to print `attachPublicKey`, the
desktop installs its own version without an account, or the newest stable release when the
desktop is an unpublished build: it runs the public `install.sh`
(`install.ps1` on Windows) over SSH with `FERRYX_VERSION` pinned to that version,
`FERRYX_INSTALL_DIR` set to `~/.ferryx/bin` and `--no-up` (`-NoUp`), then runs
`ferryx-cli service install` and probes again. A failure is `SSH_NODE_INSTALL_FAILED` with
`details.stage` = `release` (an unpublished desktop build found no release), `transport`, `download` (also when the target has neither curl nor wget),
`install`, `service` or `verify`. `FERRYX_ORIGIN` in the desktop daemon's environment overrides
the download origin (https, or http on loopback).

The desktop then asks the target's daemon for an SSH login grant and attaches through the
forwarded `gatewayPort`. A freshly installed daemon has remote access `Off`; for the grant it
starts only the gateway's loopback listener (`127.0.0.1:<gatewayPort>`, never another address)
without changing or saving the mode, so Settings still shows `Off` and the listener is not
started again when the daemon restarts until the next grant. Turning on a mode, or `Off`,
replaces or stops that listener. When the saved mode is LocalNetwork, Tailscale or Relay and its
gateway is not listening, the grant fails with `REMOTE_GATEWAY_OFF`.

On the other machine, pin those values:

```
ferryx direct-trust provision <machineId> <publicKeyBase64>
```

Repeat in the opposite direction. Both sides must provision before the direct path
can be considered.

## CLI reference

Available as `ferryx direct-trust ...` and `ferryx-cli direct-trust ...`. On Windows use
`ferryx-cli.exe`, because release `ferryx.exe` is a GUI-subsystem binary and its
stdout is not shown in a console. None of these commands start or contact the daemon.

| Command | Effect | Output |
|---|---|---|
| `identity` | Print the local public identity | `{"machineId","publicKey"}` |
| `provision <machineId> <key> [--replace]` | Pin a peer key | `{"provisioned":"<id>"}` |
| `revoke <machineId>` | Remove a pin and block automatic re-pinning | `{"machineId","revoked":true\|false}` |

- Provisioning the same key again retains the same pin.
- Provisioning a **different** key for an already pinned machine fails unless you pass
  `--replace`. Use it only when that machine really was re-keyed.
- `revoke` returns `false` when nothing was pinned. After a revoke, subsequent
  negotiations refuse that peer; existing authenticated streams follow their
  bearer/session lifetimes.
- Errors go to stderr with exit code 1.

## Desktop QUIC offer v2: LAN, NAT and IPv6 candidates

Code: `src-tauri/src/paired_host/direct_wire.rs`, `src-tauri/src/paired_host/direct/candidates.rs`,
`src-tauri/src/paired_host/direct_connect.rs`, `src-tauri/src/remote/direct_api.rs`,
`src-tauri/src/remote/direct_host_task.rs`.

- **Capability.** A host advertises `"directOfferV2": true` and its NAT class as
  `"directNatClass"` in `GET /api/v1/capabilities`, only to a caller with machine scope and
  Control permission, and only while `FERRYX_DIRECT_OFFER_V2` is not `0` on the host.
- **Version choice.** The desktop client reads the host's capabilities (1 s budget) and sends a
  v2 offer only to a host that advertised it, and only while its own `FERRYX_DIRECT_OFFER_V2` is
  not `0`. Otherwise it sends the v1 offer, byte for byte as before. A host that predates v2
  refuses any non-v1 envelope and the pair stays on the relay; a v2 host with the switch off
  answers a v2 offer with `404 DIRECT_UNSUPPORTED`.
- **Envelope.** v2 offers and answers carry `version: 2`, `candidates` (up to 8 socket addresses,
  IPv4 and IPv6) and `natClass` instead of v1's single `publicEndpoint`. The candidate list and
  the NAT class are inside the signed transcript, so the relay cannot change them.
- **Candidates.** Each side uses one IPv4 UDP socket and, when the machine has IPv6, one IPv6
  socket. It publishes:
  - server-reflexive addresses from STUN: the IPv4 mapping (asked of every STUN server, which
    also yields the NAT class) and the IPv6 mapping;
  - host (LAN) addresses of its interfaces, excluding loopback, link-local, multicast,
    unspecified, broadcast and IPv4-mapped addresses.

  Reflexive candidates are kept first when the list is cut to 8, then the list is sorted IPv4
  before IPv6. Gathering is bounded at 1 s per side. A machine without IPv6 publishes IPv4
  candidates only.
- **Connect.** Both sides punch every candidate pair, and the first pinned-certificate QUIC
  handshake wins. The client's punch is bounded at 1.2 s and its whole attempt at 3 s; the
  host's punch and accept at 3 s. The ALPN
  `ferryx-direct-v1` and the certificate pinning are unchanged, and the trust model above
  applies to v2 exactly as to v1.

- **Signalling.** The capabilities read and the offer (v1 and v2) go through the paired host's
  end-to-end encrypted tunnel. The relay refuses plaintext host requests, so a pairing without the
  machine's attach key cannot negotiate a direct route through it.

## NAT classification

One UDP socket asks two STUN servers for its mapped address and compares the full `ip:port`
(`NatClass` in `src-tauri/src/paired_host/direct/stun.rs`):

| Class | Meaning |
|---|---|
| `endpoint_independent` | Both servers saw the same `ip:port`; a punch to the published address can land |
| `endpoint_dependent` | The servers saw a different port or a different IP (per-destination mapping, or a network with several egress addresses) |
| `unknown` | Fewer than two answers; also what a missing or unrecognised value reads as |

- **One skip rule.** A v2 attempt is skipped only when both ends are `endpoint_dependent`. One
  `endpoint_independent` end, or any `unknown`, is always attempted. The client skips such a pair
  before sending an offer; the host refuses such an offer with `409 DIRECT_SYMMETRIC_NAT`.
- A skipped pair is counted under `skips` with reason `symmetric_nat`, not as a failed attempt.
- The host's class is `unknown` until its first v2 offer, so UDP is never touched at daemon start
  and a host that has not measured itself is never skipped.
- `ferryx-cli direct nat` runs the same classification for this machine (below).

## Mobile app: WebRTC DataChannel

Code: `src-tauri/src/remote/webrtc_direct.rs` (host), `ui/src/remote/webrtcCarrier.ts`,
`ui/src/remote/accountSession.ts` and `ui/src/lib/directPathUpgrade.ts` (client).

A webview cannot speak QUIC to an arbitrary peer, so the mobile app uses a WebRTC
DataChannel for its direct path. The same code runs in the mobile companion's webview.

- **Capability.** While `FERRYX_DIRECT_WEBRTC` is not `0` on the host, `GET /api/v1/capabilities`
  carries `"directWebRtcV1": true` and `"stunServers"`, a list of `stun:` URLs. The defaults are
  `stun.l.google.com:19302` and `stun.cloudflare.com:3478`, the same servers the QUIC path uses.
  There is no TURN server, so the client has no relay candidate of its own.
- **Relay first.** The account connection always opens its Noise-encrypted relay tunnel first.
  The client then reads the capabilities through that tunnel; a host without `directWebRtcV1`
  never receives a request for the offer route.
- **Signalling stays inside the tunnel.** The client posts `{sdp, sessionNonce}` to
  `POST /api/v1/direct/webrtc/offer` through the relay tunnel and gets `{sdp, sessionId}` back.
  ICE is non-trickle, and both sides gather for at most 1.5 s. The relay sees only ciphertext.
  The route is not on the relay's plaintext `/host/` allowlist, and the gateway admits it only
  from a connection that an authenticated attach session opened (`403 DIRECT_ATTACH_REQUIRED`
  otherwise). PIN-paired plaintext clients therefore always stay on the relay.
- **Host sockets.** The host binds UDP only when an offer arrives, never at start, so an OS
  firewall prompt appears only on first direct use. It binds one socket per usable interface
  address (at most 4 per address family) and takes its server-reflexive candidates from those
  same sockets. If no socket can be bound (for example a denied firewall prompt) the offer is
  answered `503 DIRECT_UNAVAILABLE` with reason `udp_blocked`.
- **What the channel carries.** One reliable, ordered DataChannel (`ferryx`) with messages of at
  most 16 KiB. It carries the same bytes as an opaque relay session: the Noise IK attach
  handshake bound to the issued `fxw1|<uuid>` session id, then FXMUX1. The attach key is pinned,
  so a relay that rewrote the SDP still could not impersonate either side.
- **Refusals.** `404 DIRECT_UNSUPPORTED` (switch off), `403 DIRECT_ATTACH_REQUIRED`,
  `400 INVALID_REQUEST`, `413 PAYLOAD_TOO_LARGE` (offer over 16 KiB), `402 REMOTE_SUSPENDED`,
  `429 CAPACITY_EXCEEDED` (8 concurrent sessions), `503 DIRECT_UNAVAILABLE`.
- **Switching to direct.** Once the DataChannel is attached, new requests and new sockets use
  it. Terminal sockets still on the relay are closed with code `1012` and reason `ROUTE_SWITCH`
  and redial through their normal reconnect path, which now dials direct and replays output from
  the host's ring buffer. The relay tunnel stays open for 60 s as a hot standby, then closes; it
  is reopened when the direct path fails or a request needs it.
- **Falling back.** The carrier closes on a DataChannel close or on ICE `failed`/`disconnected`
  (consent freshness). Traffic moves back to the relay first, then the next attempt is scheduled
  after 30 s, doubling up to 30 min; a success resets the backoff.

### Route chip and setting (mobile app)

The mobile app's header shows the connection route as a `Direct` or `Relay` chip
(`data-testid="remote-active-route"`, `ui/src/remote/RemoteApp.tsx`), with the reason beside it
while the route is the relay. Next to it a "Connection route" selector offers `Auto` and `Relay`;
`Relay` stores `ferryx.remote.directPath` = `0` in browser storage and drops a live direct path
at once, `Auto` removes the key (the default is on).

Reasons the route is the relay: `disabled`, `webrtc_unavailable`, `unsupported`,
`capabilities_failed`, or the reason the last direct attempt failed or ended (`udp_blocked`,
`capacity`, `suspended`, `offer_refused`, `ice_failed`, `ice_disconnected`, `channel_closed`,
`attach_failed`). For QA, the current route, reason and counters are published as
`window.__ferryxRouteStats`.

## Remote desktop media path

Code: `crates/ferryx-rd/ferryx-rd-app/src/direct_path.rs`,
`crates/ferryx-rd/ferryx-rd-host/src/direct_path.rs`.

Remote desktop starts on the tunnel and may then move its UDP media to a direct address. When
both ends advertise `DIRECT_PATH_ECHO`, the client decides from measurements:

- Ten echoes go to every candidate address, 100 ms apart, and replies are awaited for up to 500 ms
  after the last one (1.4 s in all). A candidate with fewer than 7 replies is out; the lowest median round trip wins. A reply counts only when it comes from the address that was
  asked.
- The winner is used only when it is at most 1.25 times the tunnel's round trip, or at most 10 ms
  more. Without a tunnel sample it must be at most 150 ms.
- On the direct path the client sends one echo a second. Media returns to the tunnel after 3
  missed echoes with nothing else received, after 6 missed echoes in any case, or after 10 s
  with the median reply above twice the tunnel's round trip plus 20 ms.
- After a return or a refused measurement the next offer waits 60 s, then 300 s, then 900 s, with
  at most four offers in one session.

With an older peer the previous rules apply: the path is verified by media received within 2 s
(500 ms for `100.64.0.0/10` addresses), and a verified path returns to the tunnel after 3 s of
silence only when the host is Windows, whose captures repeat frames.
`FERRYX_RD_DIRECT_PATH=0` keeps the media on the tunnel.

## Account lease, session lifetime and suspension

- **Admission.** On an account-enrolled host, both offer routes (`/api/v1/direct/offer` and
  `/api/v1/direct/webrtc/offer`) require a valid signed host lease and answer
  `402 REMOTE_SUSPENDED` without one. The lease is checked again right before the answer, so a
  revoke during STUN or candidate gathering refuses the offer.
- **Revocation.** When the lease is revoked or really expires, the lease watch cancels every
  account-gated QUIC bridge (v1 and v2) and every WebRTC direct session together
  (`lease_cancel_callback` in `src-tauri/src/remote/direct_api.rs`). An account suspension
  reaches direct sessions this way: the lease renewal is refused, and the sessions close.
- **Lifetime cap.** A v2 QUIC session and a WebRTC session end after
  `DIRECT_SESSION_LIFETIME` (1 h), as a backstop to the lease. The client then falls back to
  the relay and retries. v1 sessions keep their existing lifetimes.

## Telemetry and `ferryx-cli direct`

A process-wide registry (`src-tauri/src/paired_host/direct_metrics.rs`) counts, per peer and per
side (`client` dialled, `host` answered): attempts, successes, failures by reason, skips, the
current route (client side) and recent RTT samples with p50/p95. It keeps machine ids only,
never an address. The daemon answers `DaemonRequest::DirectPathStatus` from it.

Failure and skip reasons: `unsupported`, `untrusted`, `transport`, `timeout`, `suspended`,
`capacity`, `refused`, `symmetric_nat`, `slowerThanRelay`.

| Command | Effect |
|---|---|
| `ferryx-cli direct status [--json]` | Prints the daemon's live direct-path metrics |
| `ferryx-cli direct probe --machine <id> --route <relay\|direct> [--samples <n>]` | Times `GET /api/v1/capabilities` on exactly the named route and prints `{p50_ms, p95_ms, samples, route}`; never falls back to the other route. `--samples` defaults to 20 (1 to 1000). A relay probe also prints `clientRelayMs` (this machine to the relay, timed on `/healthz`), `endToEndMs` and the derived `relayHostMs`, each with p50 and p95 |
| `ferryx-cli direct nat [--json]` | Classifies this machine's NAT: `{servers, mapped_v4, mapping, udp_out}` with `udp_out` `ok` or `blocked` |

Output is JSON (pretty-printed unless `--json`). Exit codes: 0 done, 2 usage, 3 the probed route
is not available (the reason is printed), 4 the daemon is too old for `status`, 5 any other
failure.

## Switches and settings

| Name | Where | Effect |
|---|---|---|
| `FERRYX_DIRECT_OFFER_V2` | daemon (host) and desktop client | `0`: v1 offers only on that side |
| `FERRYX_DIRECT_WEBRTC` | daemon (host) | `0`: no `directWebRtcV1`, offers refused with `404` |
| `FERRYX_DIRECT_AUTO_TRUST` | either machine | `0`: no account-attested pinning (above) |
| `FERRYX_RD_DIRECT_PATH` | remote desktop client | `0`: remote desktop media stays on the tunnel |
| `ferryx.remote.directPath` | mobile app storage | `0`: the account connection stays on the relay |

Each is read at use time. `FERRYX_DIRECT_OFFER_V2` and `FERRYX_DIRECT_WEBRTC` turn off on `0`
after trimming whitespace; `FERRYX_DIRECT_AUTO_TRUST` on `0`, `false`, `off` or `no` (trimmed);
`ferryx.remote.directPath` on exactly `"0"`. The capability changes reach a client at its next
capabilities read.

## Network requirements and defaults

- QUIC offer v1: IPv4 only. Address discovery (STUN) rejects non-IPv4 mapped addresses.
- QUIC offer v2: IPv4 and IPv6 candidates, including LAN addresses, so two machines on the same
  network can connect without a NAT round trip.
- WebRTC: the browser's ICE agent and the host's candidates, IPv4 and IPv6, over UDP.
- No TURN. Pairs whose networks block outbound UDP, and v2 pairs with endpoint-dependent NAT on
  both ends, stay on the relay.
- Uses arbitrary UDP ports, not 443. Networks that block outbound UDP or
  non-443 traffic will keep the pair on the relay.
- QUIC keep-alive is 15 s and the idle timeout is 20 s
  (`src-tauri/src/paired_host/direct/quic.rs`). The desktop client does not wait for them: it
  sends a one-byte probe datagram every 500 ms and closes the connection when the host has
  acknowledged nothing for 2 s (`spawn_liveness_watch`), so a path that went silent in either
  direction falls back to the relay, and an idempotent request in flight is retried there once.
  Hosts older than 2026-11-26 do not accept datagrams and keep the idle timeout alone.

## Verification status

| Item | State |
|---|---|
| Rust compile (Windows) | pending |
| `cargo test --lib -- cli::direct_trust` | pending |
| Windows CLI smoke (identity / provision / revoke) | pending |
| End-to-end direct connection between two machines | Measured 2026-12-15 with the v1 QUIC offer; no host ran v2 or WebRTC. Clients: `ferryx-cli` v2026.1216.1 (owner Mac install and the release asset on `omarchy`). Hosts: `bb0cbcf0d1d3` daemon 2026.1208.2, `maho-mac` app 2026.1215.1. Owner Mac to `bb0cbcf0d1d3` connects direct (rows below). Evidence: `.omo/evidence/relay-perf-wave2/task-11-relay-perf-wave2.json` |
| RTT, owner Mac to `bb0cbcf0d1d3`, 200 samples per route (`ferryx-cli direct probe`) | relay p50 66.4 ms / p95 73.2 ms; direct p50 39.5 ms / p95 42.4 ms. From `omarchy` behind the same NAT: relay 45.0 / 49.1 ms, direct 38.2 / 40.2 ms. Evidence: `.omo/evidence/relay-perf-wave2/task-11-mac-probes.log`, `.omo/evidence/relay-perf-wave2/task-11-omarchy-probes.log` |
| Direct success, owner Mac to `bb0cbcf0d1d3` (registered `udp_reachable`, expected Direct) | 20/20 fresh negotiations 15 s apart, from the Mac and from `omarchy` (100%). Back to back with no gap: 14/20; the other 6 failed with an observed `429 Too Many Requests` on the offer, reported by the client as `transport`. The client drops the response body (v2026.1216.1 `direct_connect.rs:463-464`), so the host's `CAPACITY_EXCEEDED` code (8-session permit pool) is attributed from source, not observed. Evidence: `.omo/evidence/relay-perf-wave2/task-11-mac-probes-spaced.log`, `.omo/evidence/relay-perf-wave2/task-11-mac-probes.log` |
| Direct success, owner Mac to `maho-mac` (registered `symmetric_nat`, expected Relay) | 0/40 direct (20 from the Mac, 20 from `omarchy`); every attempt stays on the relay with reason `transport` ("UDP hole punch timed out without mutual confirmation"), as registered. Relay RTT p50 15.4 ms / p95 23.8 ms. `maho-mac` re-measured `endpoint_dependent`. Evidence: `.omo/evidence/relay-perf-wave2/task-11-mac-probes.log`, `.omo/evidence/relay-perf-wave2/task-11-nat-recheck.log` |
| Outbound UDP dropped on the client mid-measurement (`omarchy`) | A relay probe running at the same time completed 1000/1000 requests with no failure. The in-flight direct probe failed after 30.1 s (its HTTP timeout; the CLI probe does not switch routes). A fresh direct attempt while blocked failed in 0.3 s (`No STUN servers responded`) and stayed on the relay. After the rule was removed, direct worked again. Evidence: `.omo/evidence/relay-perf-wave2/task-11-relay-perf-wave2-failure.json` |

Update this table only with results that have been measured.
